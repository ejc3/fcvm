// Path tracer for the fleet's planet. Every pixel is a pure function of the
// frame parameters and its whole-image coordinates: random numbers are seeded by
// (whole-image pixel, frame or hold seed, sample index), never by the tile, and
// nothing is reduced across pixels, so tiles drawn by different GPUs meet
// exactly.
#include <cuda.h>
#include <cuda_runtime.h>
#include <cuda_fp16.h>

#include <cstdio>
#include <algorithm>
#include <climits>
#include <cmath>
#include <cstring>
#include <stdexcept>

#define SDF_WITH_ATLAS
#include "font_sdf.h"
#include "budget.h"
#include "checker.h"
#include "render.h"
#include "relief.h"

#define CK(x)                                                                                   \
  do {                                                                                          \
    cudaError_t e_ = (x);                                                                       \
    if (e_ != cudaSuccess) throw std::runtime_error(std::string(#x) + ": " + cudaGetErrorString(e_)); \
  } while (0)

#define TRANS_W 256
#define TRANS_H 64
#define SKY_W 128
#define SKY_H 64

// Checkerboard frames: does whole-image pixel (X, Y) draw a sample in the
// frame of slot parity `k` (cP.parity holds k & 3)? Stride 2: half the pixels,
// alternating. Stride 4: one pixel of each 2 x 2 block, in the order
// top-left, bottom-right, top-right, bottom-left over four slots.
__device__ __forceinline__ bool draws_here(uint32_t X, uint32_t Y);

struct Globals {
  const V4* noise;
  const V4* trans;
  const V4* sky;
  cudaTextureObject_t cloud;         // the clouds' billows, their detail and the map of cells (clouds.h)
  cudaTextureObject_t cloud_detail;
  cudaTextureObject_t cloud_map;
  cudaTextureObject_t relief_h;  // the baked ground (relief.h), a layer per level: height with trees, water level
  cudaTextureObject_t relief_n;  // normal x and z, what covers the rock (Surface.green), the snow line below which it is bare
  cudaTextureObject_t relief_a;  // albedo of what covers the rock, how light the rock is
  cudaTextureObject_t sdf;  // Inter's signed distance atlas (font_sdf.h)
  const short* puffs;       // smoke puffs along the glyphs' centrelines (x, y, half-width; 1/4096 em)
};

__constant__ FrameParams cP;
__device__ float g_sunvis;      // fraction of the sun the camera sees this frame (glare)
__device__ unsigned int g_bad;  // samples that came out non-finite (counted, then dropped)
__constant__ Globals cG;
__constant__ SdfGlyph cSdf[95];
__constant__ short cPuffStart[95];
__constant__ unsigned char cPuffCount[95];

// ---------------------------------------------------------------- atmosphere

__device__ __forceinline__ V3 f3(float4 v) { return v3(v.x, v.y, v.z); }

__device__ __forceinline__ void densities(float h, float* r, float* m, float* o) {
  *r = __expf(-h * (1.0f / 8.0f));
  *m = __expf(-h * (1.0f / 1.2f));
  *o = fmaxf(0.0f, 1.0f - fabsf(h - 25.0f) * (1.0f / 15.0f));
}
#define RAY_B v3(5.802e-3f, 13.558e-3f, 33.1e-3f)
#define MIE_S 9.0e-3f   // aerosols: about twice a clear day, for aerial haze
#define MIE_E 10.0e-3f
#define OZO_A v3(0.650e-3f, 1.881e-3f, 0.085e-3f)

__device__ __forceinline__ V3 extinction(float h) {
  float r, m, o;
  densities(h, &r, &m, &o);
  return RAY_B * r + v3(MIE_E * m) + OZO_A * o;
}

// Bilinear lookup in a float4 table, u and v in 0..1 (clamped).
__device__ V4 lut(const V4* t, int W, int H, float u, float v) {
  float x = sat(u) * (W - 1), y = sat(v) * (H - 1);
  int x0 = min((int)x, W - 2), y0 = min((int)y, H - 2);
  float fx = x - x0, fy = y - y0;
  V4 a = tab_fetch(t, y0 * W + x0), b = tab_fetch(t, y0 * W + x0 + 1);
  V4 c = tab_fetch(t, (y0 + 1) * W + x0), d = tab_fetch(t, (y0 + 1) * W + x0 + 1);
  auto l = [](V4 p, V4 q, float f) { return v4(p.x + (q.x - p.x) * f, p.y + (q.y - p.y) * f, p.z + (q.z - p.z) * f, p.w + (q.w - p.w) * f); };
  return l(l(a, b, fx), l(c, d, fx), fy);
}

// Transmittance from altitude h toward a direction whose cosine with the local
// vertical is mu, to the top of the atmosphere (0 if the planet is in the way).
__device__ V3 transmittance(float h, float mu) {
  V4 v = lut(cG.trans, TRANS_W, TRANS_H, mu * 0.5f + 0.5f, sqrtf(sat(h / 60.0f)));
  return v3(v.x, v.y, v.z);
}

__global__ void k_transmittance(V4* out) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y;
  if (i >= TRANS_W || j >= TRANS_H) return;
  float mu = (i / (float)(TRANS_W - 1)) * 2.0f - 1.0f;
  float vv = j / (float)(TRANS_H - 1);
  float h = vv * vv * 60.0f;
  float r = PLANET_R + h;
  // ground hit?
  float disc_g = r * r * (mu * mu - 1.0f) + PLANET_R * PLANET_R;
  if (mu < 0.0f && disc_g >= 0.0f) {
    out[j * TRANS_W + i] = v4(0, 0, 0, 0);
    return;
  }
  float d = -r * mu + sqrtf(fmaxf(r * r * (mu * mu - 1.0f) + ATMO_R * ATMO_R, 0.0f));
  const int N = 80;
  float ds = d / N;
  V3 od = v3(0);
  for (int k = 0; k < N; k++) {
    float s = (k + 0.5f) * ds;
    float rr = sqrtf(r * r + s * s + 2.0f * r * mu * s);
    od += extinction(rr - PLANET_R) * ds;
  }
  V3 T = v3(expf(-od.x), expf(-od.y), expf(-od.z));
  out[j * TRANS_W + i] = v4(T.x, T.y, T.z, 1);
}

__device__ __forceinline__ float phase_ray(float c) { return 3.0f / (16.0f * PI_F) * (1.0f + c * c); }

__device__ __forceinline__ float cloud_tex(V3 q) { return tex3D<float>(cG.cloud, q.x, q.y, q.z); }
__device__ __forceinline__ float cloud_detail_tex(V3 q) { return tex3D<float>(cG.cloud_detail, q.x, q.y, q.z); }
__device__ __forceinline__ V4 cloud_map_tex(float u, float v) {
  float4 m = tex2D<float4>(cG.cloud_map, u, v);
  return {m.x, m.y, m.z, m.w};
}
#include "clouds.h"

__device__ __forceinline__ float phase_mie(float c) {
  const float g = 0.8f;
  float k = 3.0f / (8.0f * PI_F) * (1.0f - g * g) / (2.0f + g * g);
  return k * (1.0f + c * c) / powf(1.0f + g * g - 2.0f * g * c, 1.5f);
}

// Single scattering along o + d*s, s in [0, tmax], N steps. Returns in-scattered
// radiance (for unit sun irradiance scaled by cP.sun_e) and the transmittance.
__device__ __forceinline__ float sph_alt(V3 p) { return length(v3(p.x, p.y + PLANET_R, p.z)) - PLANET_R; }

// Out of line (__noinline__ here and on the cloud, terrain, march, shadow,
// ring, landmark, sky and water functions below). Inlined into every caller,
// they made the trace kernel 42,336 instructions, and on a heavy terrain tile
// its warps waited on instruction fetch for 10.0 of the 14.3 cycles between
// issues (Nsight Compute, no_instruction). Out of line it is 12,552
// instructions and that wait 2.7 of 10.4. The arithmetic is the same.
__device__ __noinline__ V3 scatter(V3 o, V3 d, float tmax, int N, V3* trans_out) {
  V3 sun = cP.sun_dir;
  float c = dot(d, sun);
  float pr = phase_ray(c), pm = phase_mie(c);
  V3 T = v3(1.0f), L = v3(0.0f);
  // a camera above the atmosphere starts at the ray's entry into it
  float t0 = 0.0f;
  if (sph_alt(o) > 59.9f) {
    t0 = sphere_near(o, d, 59.9f);
    if (t0 < 0.0f || t0 >= tmax) {
      if (trans_out) *trans_out = T;
      return L;
    }
  }
  float span = tmax - t0;
  float ds;
  for (int k = 0; k < N; k++) {
    // quadratic spacing puts more steps near the eye
    float u0 = k / (float)N, u1 = (k + 1) / (float)N;
    float s0 = t0 + u0 * u0 * span, s1 = t0 + u1 * u1 * span;
    ds = s1 - s0;
    V3 p = o + d * (0.5f * (s0 + s1));
    float h = fmaxf(sph_alt(p), 0.0f);
    float r, m, oz;
    densities(h, &r, &m, &oz);
    V3 ext = RAY_B * r + v3(MIE_E * m) + OZO_A * oz;
    V3 stepT = v3(__expf(-ext.x * ds), __expf(-ext.y * ds), __expf(-ext.z * ds));
    float mu_s = dot(up_at(p), sun);
    V3 Ts = transmittance(fminf(h, 60.0f), mu_s);
    V3 scat = RAY_B * (r * pr) + v3(MIE_S * m * pm);
    // a cheap multiple-scattering term: isotropic, lit by a softened sun
    V3 ms = (RAY_B * r + v3(MIE_S * m)) * (0.09f * sat(mu_s * 3.0f + 0.35f));
    V3 S = (scat * Ts + ms * transmittance(h, fmaxf(mu_s, 0.0f) * 0.6f + 0.4f));
    // integrate S over the step analytically (energy conserving)
    V3 Sint = (S - S * stepT) / vmax(ext, 1e-7f);
    L += T * Sint;
    T *= stepT;
  }
  if (trans_out) *trans_out = T;
  return L * cP.sun_e;
}

// Per-frame sky radiance map around the camera, used for sky light.
__device__ V3 sky_dir_of(int i, int j) {
  float az = (i + 0.5f) / SKY_W * 2.0f * PI_F;
  float v = (j + 0.5f) / SKY_H * 2.0f - 1.0f;  // -1..1
  float el = v * fabsf(v) * 0.5f * PI_F;     // more rows near the horizon
  return v3(cosf(el) * cosf(az), sinf(el), cosf(el) * sinf(az));
}
__global__ void k_sky(V4* out) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y;
  if (i >= SKY_W || j >= SKY_H) return;
  V3 d = sky_dir_of(i, j);
  // the sky as seen from near the ground below the camera: the map lights the
  // terrain, clouds and water, which are down there even when the eye is not
  V3 o = cP.cam.pos;
  float a = alt_flat(o);
  if (a > 4.0f) o.y -= a - 4.0f;
  V3 L;
  if (d.y < -0.02f) {
    // below the horizon: haze over a dim ground
    float t = 60.0f;
    V3 T;
    L = scatter(o, d, t, 12, &T);
    float ms = sat(cP.sun_dir.y + 0.1f);
    L += T * v3(0.12f, 0.12f, 0.10f) * (cP.sun_e * (ms * 0.12f));
  } else {
    float t = sphere_far(o, d, 60.0f);
    L = scatter(o, d, fmaxf(t, 1.0f), 20, nullptr);
  }
  out[j * SKY_W + i] = v4(L.x, L.y, L.z, 1);
}
__device__ __noinline__ V3 sky_lookup(V3 d) {
  float az = atan2f(d.z, d.x);
  if (az < 0) az += 2.0f * PI_F;
  float el = asinf(clampf(d.y, -1.0f, 1.0f)) / (0.5f * PI_F);  // -1..1
  float v = el >= 0 ? sqrtf(el) : -sqrtf(-el);
  float u = az / (2.0f * PI_F);
  // manual wrap in u
  float x = u * SKY_W - 0.5f, y = (v * 0.5f + 0.5f) * SKY_H - 0.5f;
  int x0 = (int)floorf(x), y0 = (int)floorf(y);
  float fx = x - x0, fy = y - y0;
  int x1 = (x0 + 1) % SKY_W;
  x0 = (x0 + SKY_W) % SKY_W;
  int ya = max(0, min(SKY_H - 1, y0)), yb = max(0, min(SKY_H - 1, y0 + 1));
  V4 a = tab_fetch(cG.sky, ya * SKY_W + x0), b = tab_fetch(cG.sky, ya * SKY_W + x1);
  V4 c = tab_fetch(cG.sky, yb * SKY_W + x0), e = tab_fetch(cG.sky, yb * SKY_W + x1);
  V3 r0 = mix(v3(a.x, a.y, a.z), v3(b.x, b.y, b.z), fx);
  V3 r1 = mix(v3(c.x, c.y, c.z), v3(e.x, e.y, e.z), fx);
  return mix(r0, r1, fy);
}

// Sun irradiance reaching point p (before shadows).
__device__ __forceinline__ V3 sun_at(V3 p) {
  float h = fmaxf(alt_flat(p), 0.0f);
  return cP.sun_e * transmittance(h, dot(up_at(p), cP.sun_dir));
}

// ---------------------------------------------------------------- clouds

// Transmittance of sunlight through clouds reaching a ground point.
__device__ __noinline__ float cloud_shadow(V3 p, V3 l) {
  if (l.y <= 0.01f) return 1.0f;
  float t0 = sphere_near(p, l, CLOUD_BASE), t1 = sphere_near(p, l, cP.cloud_top);
  if (t0 < 0.0f || t1 < 0.0f) return 1.0f;
  // A low sun crosses 20 km or more of the layer, and five samples that far
  // apart found a cloud on almost every path, shading whole plains at once.
  // The shadow is taken from the first 8 km of the crossing, sampled every
  // 1.6 km at most: the clouds nearest the ground cast it, with the gaps
  // between them left lit.
  t1 = fminf(t1, t0 + 8.0f);
  float od = 0.0f;
  const int N = 5;
  float ds = (t1 - t0) / N;
  for (int k = 0; k < N; k++) od += cloud_density(p + l * (t0 + (k + 0.5f) * ds), false) * ds;
  // a cumulus passes on 10 to 20% of the sunlight as diffuse light even where
  // no direct ray gets through
  return 0.14f + 0.86f * __expf(-od * 0.7f);
}

// Crepuscular rays (weather `rays`): haze in the lower air, lit by the sun
// only where the clouds let it through, so the gaps between clouds throw
// beams across the view and the clouds' shadows lie across the air as dark
// bars. 12 jittered steps over the first 40 km of the ray (or up to the
// cloud or ground it meets); the sun's path is tested against the cloud body
// at two heights of the layer. Returns the light added, and in *T the haze's
// transmittance over the same span.
__device__ V3 shafts(V3 o, V3 d, float tmax, float u, float* T) {
  *T = 1.0f;
  float smax = fminf(tmax, 40.0f);
  if (cP.rays <= 0.0f || cP.sun_dir.y < -0.02f || smax <= 0.0f) return v3(0.0f);
  const int N = 12;
  float ds = smax / N;
  float c = dot(d, cP.sun_dir);
  float ph = mixf(phase_hg(c, 0.7f), phase_hg(c, 0.0f), 0.25f);
  float tb = 0.4f / fmaxf(cP.sun_dir.y, 0.05f), tt = 1.3f / fmaxf(cP.sun_dir.y, 0.05f);  // along the sun to two heights
  V3 L = v3(0.0f);
  float tr = 1.0f;
  for (int k = 0; k < N; k++) {
    V3 p = o + d * ((k + u) * ds);
    float h = alt_flat(p);
    if (h > CLOUD_BASE) continue;
    float sig = cP.rays * 0.05f * __expf(-fmaxf(h, 0.0f) * (1.0f / 2.5f));  // per km
    float hb = CLOUD_BASE - h;
    V3 pb = p + cP.sun_dir * (hb / fmaxf(cP.sun_dir.y, 0.05f));
    float od = (cloud_density(pb + cP.sun_dir * tb, false) + cloud_density(pb + cP.sun_dir * tt, false)) * 0.3f;
    float vis = __expf(-od);
    float st = __expf(-sig * ds);
    L += sun_at(p) * (tr * (1.0f - st) * ph * PI_F * vis);  // pi: the haze's brightness, set by eye
    tr *= st;
  }
  *T = tr;
  return L;
}

// ---------------------------------------------------------------- terrain

// Bake w x h texels of a level from texel (X0, Y0) on (relief.h). First the ground, with a border
// of one texel for the normals, into scratch; then what shading reads, into the level's layer.
__global__ void k_relief_ground(float4* a, float4* b, int level, int X0, int Y0, int w, int h) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y * blockDim.y + threadIdx.y;
  if (i >= w + 2 || j >= h + 2) return;
  float s = relief_texel(level);
  Ground g = relief_at(v2((X0 + i - 0.5f) * s, (Y0 + j - 0.5f) * s), s, cG.noise);
  a[j * (w + 2) + i] = make_float4(g.h, g.canopy, g.water, g.flow);
  b[j * (w + 2) + i] = make_float4(g.forest, g.tint, g.up, g.crag);
}
__device__ __forceinline__ ushort4 half4_bits(float x, float y, float z, float w) {
  __half2 a = __floats2half2_rn(x, y), b = __floats2half2_rn(z, w);
  ushort2 p = *reinterpret_cast<ushort2*>(&a), q = *reinterpret_cast<ushort2*>(&b);
  return make_ushort4(p.x, p.y, q.x, q.y);
}
__global__ void k_relief_surface(const float4* a, const float4* b, cudaSurfaceObject_t sh, cudaSurfaceObject_t sn,
                                 cudaSurfaceObject_t sa, int level, int X0, int Y0, int w, int h) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y * blockDim.y + threadIdx.y;
  if (i >= w || j >= h) return;
  float s = relief_texel(level);
  int k = (j + 1) * (w + 2) + i + 1;
  float4 c = a[k], x0 = a[k - 1], x1 = a[k + 1], z0 = a[k - w - 2], z1 = a[k + w + 2], e = b[k];
  V3 n = normalize(v3((x0.x + x0.y - x1.x - x1.y) * (0.5f / s), 1.0f, (z0.x + z0.y - z1.x - z1.y) * (0.5f / s)));
  Ground g;
  g.h = c.x; g.canopy = c.y; g.water = c.z; g.flow = c.w; g.forest = e.x; g.tint = e.y; g.up = e.z; g.crag = e.w;
  Surface m = relief_surface(v2((X0 + i + 0.5f) * s, (Y0 + j + 0.5f) * s), g, s, cG.noise);
  int tx = (X0 + i) & (RELIEF_N - 1), ty = (Y0 + j) & (RELIEF_N - 1);
  surf2DLayeredwrite(make_float2(g.h + g.canopy, g.water), sh, tx * 8, ty, level);
  surf2DLayeredwrite(half4_bits(n.x, n.z, m.green, m.snow), sn, tx * 8, ty, level);
  surf2DLayeredwrite(half4_bits(m.albedo.x, m.albedo.y, m.albedo.z, m.rock), sa, tx * 8, ty, level);
}

// The level a point is read from: the finest whose reach covers its distance to the camera, eased
// into the next one over the last third of its range.
struct Lod { int l; float f; };
__device__ __forceinline__ Lod relief_lod(V3 p) {
  V3 e = p - cP.cam.pos;
  float x = 0.5f * log2f(fmaxf(dot(e, e), 1e-9f) * (1.0f / (RELIEF_REACH * RELIEF_S0 * RELIEF_REACH * RELIEF_S0)));
  float fl = floorf(x);
  Lod r;
  r.l = (int)fl + 1;
  r.f = sat((x - fl - 0.68f) * 3.125f);
  if (r.l < cP.relief_min) { r.l = cP.relief_min; r.f = 0.0f; }
  if (r.l >= cP.relief_max) { r.l = cP.relief_max; r.f = 0.0f; }
  return r;
}
__device__ __forceinline__ float4 relief_tex(cudaTextureObject_t t, V3 p, Lod r) {
  float k = 1.0f / (RELIEF_N * RELIEF_S0) / (float)(1 << r.l);
  float4 a = tex2DLayered<float4>(t, p.x * k, p.z * k, r.l);
  if (r.f > 0.0f) {
    float4 b = tex2DLayered<float4>(t, p.x * k * 0.5f, p.z * k * 0.5f, r.l + 1);
    a.x += (b.x - a.x) * r.f; a.y += (b.y - a.y) * r.f; a.z += (b.z - a.z) * r.f; a.w += (b.w - a.w) * r.f;
  }
  return a;
}
// Ground (with trees) and water level at p.
__device__ __noinline__ V2 relief_hw(V3 p) {
  Lod r = relief_lod(p);
  float k = 1.0f / (RELIEF_N * RELIEF_S0) / (float)(1 << r.l);
  float2 a = tex2DLayered<float2>(cG.relief_h, p.x * k, p.z * k, r.l);
  if (r.f > 0.0f) {
    float2 b = tex2DLayered<float2>(cG.relief_h, p.x * k * 0.5f, p.z * k * 0.5f, r.l + 1);
    a.x += (b.x - a.x) * r.f; a.y += (b.y - a.y) * r.f;
  }
  return v2(a.x, a.y);
}
__device__ __forceinline__ float relief_ground(V3 p) {
  V2 hw = relief_hw(p);
  return fmaxf(hw.x, hw.y);
}

// Intersect the ray with terrain and sea. Returns distance or -1. `tol` is the
// accepted miss as a fraction of distance (about a pixel's angle).
__device__ __noinline__ float march_terrain(V3 o, V3 d, float tmin, float tmax, int max_steps, float tol = 0.0008f) {
  float t = tmin, tp = tmin;
  for (int i = 0; i < max_steps; i++) {
    V3 p = o + d * t;
    float a = alt_flat(p);
    float dh = a - relief_ground(p);
    if (dh < tol * t + 0.00005f) {
      if (i == 0) return t;
      // bisect between tp (above) and t (below)
      float lo = tp, hi = t;
      for (int k = 0; k < 6; k++) {
        float m = 0.5f * (lo + hi);
        V3 q = o + d * m;
        if (alt_flat(q) < relief_ground(q)) hi = m; else lo = m;
      }
      return 0.5f * (lo + hi);
    }
    float rise = d.y + (p.x * d.x + p.z * d.z) * (1.0f / PLANET_R);
    if (a > TERRAIN_MAX && rise > 0.0f) return -1.0f;
    tp = t;
    t += fmaxf(dh * 0.45f, 0.0004f + 0.0012f * t);
    if (t > tmax) return -1.0f;
  }
  return -1.0f;
}

// 1 if the sun (direction l) is visible from p over the terrain.
__device__ __noinline__ float ring_cover(V3 o, V3 d);  // the orbital ring's opacity along a ray (below)

__device__ __noinline__ float terrain_shadow(V3 p, V3 l) {
  float t = 0.0008f;
  const int n = cP.hq ? 160 : 72;  // the high-quality path follows long low-sun shadows further
  for (int i = 0; i < n; i++) {
    V3 q = p + l * t;
    float a = alt_flat(q);
    if (a > TERRAIN_MAX) break;
    float dh = a - relief_ground(q);
    if (dh < 0.0f) return 0.0f;
    t += fmaxf(dh * 0.5f, 0.0008f + 0.006f * t);
    if (t > (cP.hq ? 60.0f : 40.0f)) break;
  }
  return 1.0f;
}

struct Material {
  V3 albedo;
  float rough;
  V3 n;
};

// The surface at p, from the baked ground, under the weather's snow line.
__device__ __noinline__ Material terrain_material(V3 p) {
  Lod r = relief_lod(p);
  float4 a = relief_tex(cG.relief_n, p, r), b = relief_tex(cG.relief_a, p, r);
  // Below the texels: breakup a few of them wide, laid on slopes rather than stretched down them.
  float k = 1.0f / (4.6f * relief_texel(r.l));
  V2 q = v2(p.x + 0.6f * p.y, p.z + 0.9f * p.y) * k;
  float n1 = noise(q, cG.noise), n2 = noise(q * 2.03f + v2(5.2f, 1.3f), cG.noise);
  if (r.f > 0.0f) {
    n1 = mixf(n1, noise(q * 0.5f, cG.noise), r.f);
    n2 = mixf(n2, noise(q * 1.015f + v2(5.2f, 1.3f), cG.noise), r.f);
  }
  Material m;
  float d = 0.6f * n1 + 0.4f * n2;
  float snow = smoothstepf(cP.snow_line - 0.05f, cP.snow_line + 0.05f, a.w + 0.10f * d);
  float green = smoothstepf(-0.05f, 0.05f, a.z + 0.13f * d);
  float bump = mixf(mixf(0.18f, 0.10f, green), 0.03f, snow);
  float nx = a.x + bump * n1, nz = a.y + bump * n2;
  m.n = normalize(v3(nx, sqrtf(fmaxf(1.0f - a.x * a.x - a.y * a.y, 0.0025f)), nz));
  V3 rock = mix(v3(0.285f, 0.245f, 0.20f), v3(0.27f, 0.265f, 0.262f), smoothstepf(0.4f, 1.3f, p.y)) * b.w;
  m.albedo = mix(mix(rock, v3(b.x, b.y, b.z), green) * (1.0f + 0.4f * d), v3(0.86f, 0.88f, 0.92f), snow);
  m.rough = mixf(mixf(0.72f, 0.95f, green), 0.4f, snow);
  return m;
}

__device__ __forceinline__ V3 cosine_dir(V3 n, float u1, float u2) {
  float r = sqrtf(u1), phi = 2.0f * PI_F * u2;
  V3 t = fabsf(n.y) < 0.99f ? normalize(cross(v3(0, 1, 0), n)) : v3(1, 0, 0);
  V3 b = cross(n, t);
  return normalize(t * (r * cosf(phi)) + b * (r * sinf(phi)) + n * sqrtf(fmaxf(0.0f, 1.0f - u1)));
}

// Direction toward a random point of the sun's disc (soft shadows).
__device__ V3 sun_sample(float u1, float u2) {
  V3 s = cP.sun_dir;
  V3 t = normalize(cross(fabsf(s.y) < 0.99f ? v3(0, 1, 0) : v3(1, 0, 0), s));
  V3 b = cross(s, t);
  float r = 0.012f * sqrtf(u1), a = 2.0f * PI_F * u2;
  return normalize(s + t * (r * cosf(a)) + b * (r * sinf(a)));
}

__device__ float ggx_spec(V3 n, V3 v, V3 l, float rough, float f0) {
  V3 hv = v + l;
  float hl = dot(hv, hv);
  if (hl < 1e-12f) return 0.0f;  // looking straight at the sun past the point: no half vector
  V3 h = hv * rsqrtf(hl);
  float nh = fmaxf(dot(n, h), 0.0f), nl = fmaxf(dot(n, l), 0.0f), nv = fmaxf(dot(n, v), 1e-3f);
  float a = rough * rough, a2 = a * a;
  float dd = nh * nh * (a2 - 1.0f) + 1.0f;
  float D = a2 / (PI_F * dd * dd);
  float k = a * 0.5f;
  float G = (nl / (nl * (1 - k) + k)) * (nv / (nv * (1 - k) + k));
  // clamped: with the sun straight behind the eye dot(h, v) rounds to just over
  // 1, and the fast-math powf of a negative base is NaN
  float F = f0 + (1.0f - f0) * powf(sat(1.0f - dot(h, v)), 5.0f);
  return D * G * F / (4.0f * nv) ;  // already multiplied by nl via G/nl cancellation
}

// Light from the viewers' lights at p with normal n (no shadows).
__device__ V3 point_lights(V3 p, V3 n) {
  V3 L = v3(0.0f);
  for (int i = 0; i < cP.n_lights; i++) {
    V3 dl = cP.lights[i].pos - p;
    float d2 = dot(dl, dl);
    if (d2 > 9.0f) continue;
    float nd = fmaxf(dot(n, dl * rsqrtf(d2)), 0.0f);
    L += cP.lights[i].color * (nd * 0.004f / (d2 + 1e-4f));
  }
  return L;
}

// ---------------------------------------------------------------- text geometry

// Signed distance (em, positive outside) from (x, y) on a text's baseline
// frame to the nearest glyph of the text, from the atlas; SDF_SPREAD where no
// glyph cell reaches. Glyph i sits gx[i] along and, for landmark letters,
// gy[i] up.
__device__ float sdf_dist(const GText& g, float x, float y) {
  float best = SDF_SPREAD;
  for (int i = 0; i < g.len; i++) {
    unsigned char c = g.ch[i];
    if (c < 33 || c > 126) continue;
    const SdfGlyph& gl = cSdf[c - 32];
    float cx = (x - g.gx[i]) * SDF_PX_PER_EM - gl.ox;  // texels from the cell's left edge
    float cy = -(y - g.gy[i]) * SDF_PX_PER_EM - gl.oy;
    if (cx < 0.0f || cy < 0.0f || cx > gl.w || cy > gl.h) continue;
    float v = tex2D<float>(cG.sdf, gl.ax + cx, gl.ay + cy);
    best = fminf(best, (v * 255.0f - 128.0f) * (SDF_SPREAD / 127.0f));
  }
  return best;
}

#define LANDMARK_DEPTH 0.22f  // em: how thick the letters are

// Landmark letters: the glyphs extruded LANDMARK_DEPTH em, distance in em in
// the letters' frame (x along the row, y up, z toward where the camera was).
__device__ float landmark_sdf(const GText& g, V3 q) {
  float d2 = sdf_dist(g, q.x, q.y);
  float dz = fabsf(q.z) - 0.5f * LANDMARK_DEPTH;
  float ox = fmaxf(d2, 0.0f), oz = fmaxf(dz, 0.0f);
  return sqrtf(ox * ox + oz * oz) + fminf(fmaxf(d2, dz), 0.0f);
}

// A ray (km) in a landmark's frame (em): origin and direction per km.
__device__ __forceinline__ void landmark_ray(const GText& g, V3 o, V3 d, V3* ol, V3* dl) {
  V3 n = cross(g.right, g.up);
  V3 oc = o - g.center;
  *ol = v3(dot(oc, g.right), dot(oc, g.up), dot(oc, n)) / g.height;
  *dl = v3(dot(d, g.right), dot(d, g.up), dot(d, n)) / g.height;
}

// The span (km) of a ray inside a landmark's bounds; false when it misses.
__device__ bool landmark_box(const GText& g, V3 ol, V3 dl, float* ta, float* tb) {
  V3 lo = v3(-0.3f, g.ylo - 0.3f, -0.5f * LANDMARK_DEPTH - 0.3f);
  V3 hi = v3(g.width + 0.3f, g.yhi + 0.3f, 0.5f * LANDMARK_DEPTH + 0.3f);
  float t0 = 0.0f, t1 = 1e9f;
  float oa[3] = {ol.x, ol.y, ol.z}, da[3] = {dl.x, dl.y, dl.z}, la[3] = {lo.x, lo.y, lo.z}, ha[3] = {hi.x, hi.y, hi.z};
  for (int k = 0; k < 3; k++) {
    if (fabsf(da[k]) < 1e-9f) {
      if (oa[k] < la[k] || oa[k] > ha[k]) return false;
      continue;
    }
    float a = (la[k] - oa[k]) / da[k], b = (ha[k] - oa[k]) / da[k];
    if (a > b) { float tt = a; a = b; b = tt; }
    t0 = fmaxf(t0, a);
    t1 = fminf(t1, b);
  }
  *ta = t0;
  *tb = t1;
  return t1 > t0;
}

// Sunlight reaching p past the landmark letters (1: none in the way, 0: a
// letter in the way). The letters cast their shadows on the terrain through
// this.
__device__ __noinline__ float landmark_vis(V3 p, V3 l) {
  for (int i = 0; i < cP.n_text; i++) {
    const GText& g = cP.text[i];
    if (!casts_landmark_shadow(g)) continue;
    V3 ol, dl;
    landmark_ray(g, p, l, &ol, &dl);
    float ta, tb;
    if (!landmark_box(g, ol, dl, &ta, &tb)) continue;
    float t = ta;
    for (int it = 0; it < 40 && t < tb; it++) {
      float dist = landmark_sdf(g, ol + dl * t);
      if (dist < 0.01f) return 0.0f;  // whole while the word is up (a hold keys on it)
      t += dist * g.height;
    }
  }
  return 1.0f;
}

// Radiance leaving a terrain point toward the eye, with one bounce of sky and ground light.
__device__ V3 shade_terrain(V3 p, V3 rd, float t, float pix, Rng& rng, bool full, V3* alb_out = nullptr,
                             V3* nrm_out = nullptr) {
  Material m = terrain_material(p);
  V3 n = m.n;
  if (alb_out) *alb_out = m.albedo;
  if (nrm_out) *nrm_out = n;
  float lift = 0.0003f + 0.7f * t * pix;  // off the surface by about a pixel
  V3 v = -rd;
  V3 L = v3(0.0f);
  // sun
  V3 l = sun_sample(rng.next(), rng.next());
  float nl = dot(n, l);
  V3 Es = sun_at(p);
  if (nl > 0.0f && Es.x + Es.y + Es.z > 1e-4f) {
    float vis = full ? terrain_shadow(p + n * lift, l) : 1.0f;
    if (vis > 0.0f) vis *= cloud_shadow(p, l) * (1.0f - ring_cover(p, l));
    if (vis > 0.0f && full) vis *= landmark_vis(p + n * 0.003f, l);
    float spec = ggx_spec(n, v, l, m.rough, 0.03f);
    L += Es * (vis * (nl / PI_F)) * m.albedo + Es * (vis * spec);
  }
  // one bounce: sky or lit ground
  V3 bd = cosine_dir(n, rng.next(), rng.next());
  V3 Lin;
  float th = !full ? -1.0f
             : cP.hq ? march_terrain(p + n * lift, bd, 0.0f, 8.0f, 40, 0.004f)
                     : march_terrain(p + n * lift, bd, 0.0f, 6.0f, 20, 0.004f);
  if (th < 0.0f) {
    Lin = sky_lookup(bd);
  } else {
    V3 q = p + n * lift + bd * th;
    Material m2 = terrain_material(q);
    V3 n2 = m2.n;
    if (cP.hq) {
      // the high-quality path: the bounce point's sunlight is shadowed, and
      // its own light comes from a second bounce (sky, or the ground's
      // albedo under the sky)
      float vis2 = terrain_shadow(q + n2 * 0.001f, cP.sun_dir);
      V3 bd2 = cosine_dir(n2, rng.next(), rng.next());
      float th2 = march_terrain(q + n2 * 0.001f, bd2, 0.0f, 6.0f, 20, 0.004f);
      V3 L2 = th2 < 0.0f ? sky_lookup(bd2) : m2.albedo * sky_lookup(v3(0, 1, 0)) * 0.6f;
      Lin = m2.albedo * (sun_at(q) * (vis2 * fmaxf(dot(n2, cP.sun_dir), 0.0f) / PI_F) + L2);
    } else {
      Lin = m2.albedo * (sun_at(q) * (fmaxf(dot(n2, cP.sun_dir), 0.0f) * 0.75f / PI_F) + sky_lookup(v3(0, 1, 0)) * 0.6f);
    }
  }
  L += m.albedo * Lin;
  L += m.albedo * point_lights(p, n);
  return L;
}

__device__ V3 sun_disc(V3 rd) {
  float c = dot(rd, cP.sun_dir);
  const float cr = 0.99997f;  // ~0.45 deg radius
  if (c < cr) return v3(0.0f);
  float x = sat((c - cr) / (1.0f - cr));
  float limb = 0.55f + 0.45f * sqrtf(x);
  return cP.sun_e * (limb * 9000.0f * smoothstepf(0.0f, 0.15f, x));
}

__device__ V3 stars(V3 rd) {
  float night = smoothstepf(0.02f, -0.12f, cP.sun_dir.y);
  if (night <= 0.0f || rd.y < 0.0f) return v3(0.0f);
  V3 q = rd * 700.0f;
  int ix = (int)floorf(q.x), iy = (int)floorf(q.y), iz = (int)floorf(q.z);
  uint32_t h = hash4((uint32_t)ix, (uint32_t)iy, (uint32_t)iz, 77u);
  if ((h & 1023u) > 2u) return v3(0.0f);
  V3 c = v3(ix + 0.5f, iy + 0.5f, iz + 0.5f) - q;
  float b = __expf(-dot(c, c) * 6.0f) * u01(hash_u32(h)) * night * 2.0f;
  return v3(b * 0.9f, b * 0.95f, b);
}

// The orbital ring: a band 120 km wide on a cylinder of radius R + 420 km
// around an axis through the planet's centre, its inner face toward the
// planet. ring_hit gives the distance to the band along o + d*s, or -1.
#define RING_R (PLANET_R + 420.0f)
#define RING_W 120.0f
__device__ __forceinline__ V3 ring_axis() { return normalize(v3(0.25f, 0.095f, 1.0f)); }  // arcs about 28 degrees up over the south
// In float: the stable form of the quadratic keeps the roots to about 1e-7
// relative (half a metre at the ring) with no cancellation, and the T4 runs
// double precision at 1/32 rate; sky rays from every bounce come through here.
__device__ float ring_hit(V3 o, V3 d) {
  V3 a = ring_axis();
  V3 c = v3(o.x, o.y + PLANET_R, o.z);  // relative to the planet's centre
  float oa = dot(c, a), da = dot(d, a);
  V3 pp = c - a * oa, qq = d - a * da;  // perpendicular to the axis
  float A = dot(qq, qq), B = 2.0f * dot(pp, qq);
  float Cc = (dot(pp, pp) - RING_R * RING_R);
  float disc = B * B - 4.0f * A * Cc;
  if (A < 1e-12f || disc < 0.0f) return -1.0f;
  float qv = -0.5f * (B + copysignf(sqrtf(disc), B));
  float t0 = qv / A, t1 = Cc / qv;
  float ts[2] = {fminf(t0, t1), fmaxf(t0, t1)};
  for (int i = 0; i < 2; i++) {
    float t = ts[i];
    if (t <= 0.0f) continue;
    if (fabsf(oa + t * da) <= RING_W * 0.5f) return t;
  }
  return -1.0f;
}

// Where a point of the band lies on it: u across the band (0 at one rail, 1
// at the other) and phi around it (radians).
__device__ __forceinline__ V2 ring_uv(V3 c, V3 a) {
  float h = dot(c, a);
  V3 radial = normalize(c - a * h);
  V3 b = normalize(cross(a, radial));
  V3 e = normalize(cross(b, a));
  return v2(h / RING_W + 0.5f, atan2f(dot(c, b), dot(c, e)));
}

// The band's structure across its width: two rails, lattice lanes at the
// edges, two open gaps crossed by trusses, solar lanes and plated lanes.
// Returns the opacity; *kind is 0 plate, 1 solar, 2 rail, 3 lattice.
__device__ float ring_alpha(V2 uv, int* kind) {
  float u = uv.x;
  float spoke = fractf(uv.y * (180.0f / PI_F) * 2.0f);  // trusses every half degree
  bool truss = spoke < 0.06f;
  *kind = 0;
  if (u < 0.02f || u > 0.98f) { *kind = 2; return 1.0f; }
  if (u < 0.12f || u > 0.88f) {  // lattice: a grid of beams with sky between them
    *kind = 3;
    float g = fractf(uv.y * (180.0f / PI_F) * 20.0f), k = fractf(u * 50.0f);
    return (g < 0.18f || k < 0.18f || truss) ? 0.9f : 0.12f;
  }
  if ((u > 0.19f && u < 0.23f) || (u > 0.71f && u < 0.75f)) return truss ? 0.9f : 0.0f;  // open gaps
  if ((u > 0.30f && u < 0.47f) || (u > 0.53f && u < 0.64f)) { *kind = 1; return 1.0f; }
  return 1.0f;
}

// Opacity of the band along o + d*s (0 where nothing is hit).
__device__ __noinline__ float ring_cover(V3 o, V3 d) {
  float t = ring_hit(o, d);
  if (t <= 0.0f) return 0.0f;
  V3 p = o + d * t;
  int k;
  return ring_alpha(ring_uv(v3(p.x, p.y + PLANET_R, p.z), ring_axis()), &k);
}

__device__ V3 ring_shade(V3 o, V3 d, float t, float* alpha) {
  V3 a = ring_axis();
  V3 p = o + d * t;
  V3 c = v3(p.x, p.y + PLANET_R, p.z);
  V2 uv = ring_uv(c, a);
  int kind;
  *alpha = ring_alpha(uv, &kind);
  V3 radial = normalize(c - a * dot(c, a));
  V3 n = dot(radial, d) > 0.0f ? -radial : radial;  // the face toward the viewer
  // plates: seams every 0.02 degrees around and five across each lane; each
  // plate a slightly different shade
  float pa = uv.y * 2865.0f;
  float panel = fractf(pa), lane = fractf(uv.x * 25.0f);
  float seam = smoothstepf(0.0f, 0.05f, panel) * smoothstepf(1.0f, 0.95f, panel) * smoothstepf(0.0f, 0.1f, lane) *
               smoothstepf(1.0f, 0.9f, lane);
  float shade = 0.85f + 0.3f * u01(hash_u32((uint32_t)(int)floorf(pa) * 31u + (uint32_t)(int)floorf(uv.x * 25.0f)));
  V3 alb;
  float rough, f0;
  if (kind == 1) { alb = v3(0.05f, 0.07f, 0.13f); rough = 0.12f; f0 = 0.06f; }        // solar lanes
  else if (kind == 2) { alb = v3(0.85f, 0.83f, 0.8f); rough = 0.25f; f0 = 0.5f; }   // rails
  else if (kind == 3) { alb = v3(0.45f, 0.44f, 0.43f); rough = 0.5f; f0 = 0.04f; }  // lattice
  else { alb = v3(0.72f, 0.71f, 0.7f) * shade; rough = 0.45f; f0 = 0.04f; }         // plates
  alb = alb * (0.6f + 0.4f * seam);
  // in the planet's shadow?
  V3 l = cP.sun_dir;
  float bb = dot(c, l), cc = dot(c, c) - PLANET_R * PLANET_R;
  bool lit = !(bb < 0.0f && bb * bb - cc > 0.0f);
  float nl = fmaxf(dot(n, l), 0.0f);
  V3 v = -d;
  V3 col = lit ? cP.sun_e * (alb * (nl / PI_F) + v3(ggx_spec(n, v, l, rough, f0))) : v3(0.0f);
  // lights along the seams, brightest on its dark side
  float lights = (1.0f - seam) * (kind == 0 ? 1.0f : 0.3f) * (lit ? 0.12f : 1.0f);
  col += v3(1.0f, 0.75f, 0.45f) * (0.8f * lights);
  // light from the planet's day side below it: the inner face sees a
  // hemisphere of sunlit ground and cloud (albedo about 0.3)
  col += alb * cP.sun_e * (0.12f * sat(cP.sun_dir.y * 4.0f + 0.3f));
  return col;
}

__device__ __noinline__ V3 sky_ray(V3 o, V3 d, bool with_sun) {
  float tt = sphere_far(o, d, 60.0f);
  V3 T;
  int n = sph_alt(o) > 15.0f ? 40 : 24;  // the limb seen from high up is a long path
  V3 L = scatter(o, d, fmaxf(tt, 1.0f), n, &T);
  V3 behind = stars(d);
  if (with_sun) behind += sun_disc(d);
  float tr = ring_hit(o, d);
  if (tr > 0.0f) {  // the ring, over the sun and stars where it is opaque
    float al;
    V3 rc = ring_shade(o, d, tr, &al);
    behind = rc * al + behind * (1.0f - al);
  }
  return L + behind * T;
}

// Water at p (on the sea, or on a lake at `level`).
__device__ __noinline__ V3 shade_water(V3 p, V3 rd, float t, float level, Rng& rng, bool full) {
  float wt = cP.wave_t;
  // gusts: patches a few hundred metres across where the wind roughens the
  // water and calm ones that mirror, which still read from kilometres away
  float gust = smoothstepf(-0.2f, 0.5f, noise(v2(p.x, p.z) * 2.2f + v2(GUST_RATE_X * wt, GUST_RATE_Z * wt), cG.noise));
  // Waves from 40 m down to a metre, crests across the wind. What a pixel cannot
  // carry blurs the reflection instead: the slope is jittered by its spread.
  float foot = t * 2.0f * cP.cam.tan_half / cP.full_h;
  float graze = fmaxf(-rd.y, 0.03f), lam = 0.040f, amp = 0.020f + 0.045f * gust, lost = 0.0f;
  V2 g = v2(0.0f, 0.0f), q = v2(p.x, p.z);
  for (int i = 0; i < WAVES; i++) {
    float k = smoothstepf(1.0f, 4.0f, lam * graze / fmaxf(foot, 1e-7f)), dir = 0.45f + 1.9f * (float)i;
    float ca = cosf(0.35f * sinf(dir)), sa = sinf(0.35f * sinf(dir));
    if (k > 0.0f) {
      V3 w = noised(v2((q.x * ca + q.y * sa) / lam + wt * WAVE_RATE(i), (q.y * ca - q.x * sa) / (2.2f * lam) + 7.0f * i), cG.noise);
      float gx = w.y * amp * k, gz = w.z * amp * k * (1.0f / 2.2f);
      g = g + v2(gx * ca - gz * sa, gx * sa + gz * ca);
    }
    lost += amp * amp * (1.0f - k * k);
    lam *= 0.52f;
    amp *= 0.86f;
  }
  {
    float r = 0.55f * sqrtf(lost * -logf(fmaxf(1.0f - rng.next(), 1e-6f))), ang = 6.2831853f * rng.next();
    g = g + v2(r * cosf(ang), r * sinf(ang));
  }
  V3 n = normalize(v3(-g.x, 1.0f, -g.y));
  V3 v = -rd;
  float cv = fmaxf(dot(n, v), 0.0f);
  float F = 0.02f + 0.98f * powf(sat(1.0f - cv), 5.0f);
  V3 r = reflect(rd, n);
  if (r.y < 0.004f) r = normalize(v3(r.x, 0.004f, r.z));
  // reflection
  V3 R;
  float tr = full ? march_terrain(p + v3(0, 0.0005f, 0), r, 0.0f, 80.0f, cP.hq ? 800 : 200, 0.002f) : -1.0f;
  if (tr >= 0.0f) {
    // the reflected slope: its material in sun and sky light, without shadows
    V3 qh = p + r * tr;
    Material m2 = terrain_material(qh);
    V3 n2 = m2.n;
    V3 Ls = sun_at(qh) * (fmaxf(dot(n2, cP.sun_dir), 0.0f) / PI_F) + sky_lookup(n2.y > 0.0f ? n2 : v3(0, 1, 0));
    V3 Tair;
    V3 ins = scatter(p, r, tr, 6, &Tair);
    R = m2.albedo * Ls * Tair + ins;
  } else {
    R = sky_ray(p, r, false);
    if (full) {
      CloudOut c = march_clouds(p, r, 1e9f, 40, rng.next(), true);
      if (c.T < 0.999f) {
        // behind the haze up to it, as the eye sees a cloud
        V3 Tc;
        V3 ins = scatter(p, r, c.depth, 6, &Tc);
        R = R * c.T + c.L * Tc + ins * (1.0f - c.T);
      }
    }
  }
  // glitter of the sun
  V3 l = sun_sample(rng.next(), rng.next());
  float vis = (full && l.y > 0.0f) ? terrain_shadow(p + v3(0, 0.002f, 0), l) * cloud_shadow(p, l) * (1.0f - ring_cover(p, l)) : 1.0f;
  if (full && vis > 0.0f) vis *= landmark_vis(p + v3(0, 0.002f, 0), l);
  V3 spec = sun_at(p) * (ggx_spec(n, v, l, fminf(0.07f + 0.004f * t, 0.3f), 0.02f) * vis);
  // body of the water: seabed seen through absorbing water
  float depth_m = fmaxf(level - relief_hw(p).x, 0.0f) * 1000.0f;
  V3 sigma = v3(0.32f, 0.055f, 0.028f);  // per metre
  V3 path = vexp(sigma * (-2.2f * fminf(depth_m, 300.0f)));
  V3 Ein = sun_at(p) * (fmaxf(cP.sun_dir.y, 0.0f) / PI_F) + sky_lookup(v3(0, 1, 0)) * 0.8f;
  V3 bed = v3(0.55f, 0.5f, 0.38f) * Ein;
  V3 deep = v3(0.004f, 0.020f, 0.032f) * Ein * 3.0f;
  V3 body = bed * path + deep * (v3(1.0f) - path);
  // foam on the shore: surf on the sea, a thin bright line on lakes; the band
  // widens with distance so the shore still shows as a line a pixel or so wide
  float band = 1.6f + 2.2f * t;  // metres of depth
  float foam = smoothstepf(band, 0.0f, depth_m) * sat(noise(v2(p.x, p.z) * 520.0f + v2(wt * 3.0f, 0.0f), cG.noise) * 1.5f + 0.4f);
  if (level > 0.0f) foam *= 0.45f;
  body = mix(body, Ein * 0.75f, foam);
  return body * (1.0f - F) + R * F + spec;
}

struct Hit {
  V3 L;
  V3 alb;      // the share of L a surface's albedo scales (1 where none does): the denoiser's guide
  V3 nrm;      // the first hit's normal (toward the eye where a cloud or the sky is what shows)
  float dist;  // primary distance, 1e9 for sky
  float id;    // 0 sky, 1 land, 2 water (what lies behind any cloud)
  bool cloud = false;  // a cloud is most of what the pixel shows (CLOUD_BIT of its packed normal)
};

// One thread: how much of the sun the camera sees (terrain, then clouds).
__global__ void k_sunvis() {
  V3 o = cP.cam.pos;
  float v = cP.sun_dir.y > -0.1f ? terrain_shadow(o, cP.sun_dir) : 0.0f;
  if (v > 0.0f) v *= cloud_shadow(o, cP.sun_dir) * (1.0f - ring_cover(o, cP.sun_dir));
  g_sunvis = v;
}

// The eye ray's distance to terrain or sea, or -1.
__device__ __forceinline__ float primary_march(V3 o, V3 d, float pix) {
  float far = march_reach(alt_flat(o));
  return march_terrain(o, d, 0.0f, far, far > 360.0f ? 420 : 340, fmaxf(0.6f * pix, 0.0002f));
}

// th_pre: the eye ray's march, when k_march already took it (-2 when not).
__device__ Hit trace(V3 o, V3 d, float pix, Rng& rng, float th_pre = -2.0f) {
  Hit hres;
  hres.alb = v3(1.0f);
  hres.nrm = -d;
  float th = th_pre > -1.5f ? th_pre : primary_march(o, d, pix);
  const bool over_cirrus = alt_flat(o) > CIRRUS_KM;
  V3 L;
  if (th >= 0.0f) {
    V3 p = o + d * th;
    V2 hw = relief_hw(p);
    float h = hw.x, wl = hw.y;
    if (h <= wl) {
      L = shade_water(p, d, th, wl, rng, true);
      hres.id = 2.0f;
      hres.nrm = v3(0.0f, 1.0f, 0.0f);
    } else {
      V3 a, n;
      L = shade_terrain(p, d, th, pix, rng, true, &a, &n);
      hres.id = 1.0f;
      hres.alb = a;
      hres.nrm = n;
    }
    V3 T;
    V3 ins = scatter(o, d, th, cP.hq ? 12 : 8, &T);
    L = L * T + ins;
    hres.alb = mix(v3(1.0f), hres.alb, lum(T));  // the haze in front is not the surface's
    hres.dist = th;
  } else {
    L = sky_ray(o, d, true);
    if (!over_cirrus) {
      float Tc;
      V3 ci = cirrus(o, d, &Tc);
      L = L * Tc + ci;
    }
    hres.dist = 1e9f;
    hres.id = 0.0f;
  }
  // clouds in front of whatever was hit
  CloudOut c = march_clouds(o, d, th >= 0.0f ? th : 1e9f, 96, rng.next(), false);
  if (c.T < 0.999f) {
    V3 Ta;
    V3 ins = scatter(o, d, c.depth, 8, &Ta);
    L = L * c.T + c.L * Ta + ins * (1.0f - c.T);
    hres.alb = mix(v3(1.0f), hres.alb, c.T);
  }
  // Where the cloud is most of what the pixel shows, its distance is the one
  // that moves with the camera: reprojecting a near cloud through the terrain
  // behind it (or through the sky, at infinity) smeared it across the window.
  // The hit kind stays that of what lies behind it. Over land and water, where
  // the depth also decides which texels count, only a nearly opaque cloud
  // takes over: a thin one would split the ground into islands.
  if (c.T < (hres.id == 0.0f ? 0.5f : 0.2f)) {
    hres.dist = c.depth;
    hres.nrm = -d;
    hres.cloud = true;
  }
  // from above it, the high ice lies in front of everything under it
  if (over_cirrus) {
    float Tc;
    V3 ci = cirrus(o, d, &Tc);
    L = L * Tc + ci;
  }
  // crepuscular rays, in front of the cloud or ground they reach
  if (cP.rays > 0.0f) {
    float Tr;
    V3 sh = shafts(o, d, c.T < 0.5f ? c.depth : (th >= 0.0f ? th : 1e9f), rng.next(), &Tr);
    L = L * Tr + sh;
  }
  hres.L = L;
  return hres;
}

// ---------------------------------------------------------------- text

// Per text, once per frame (k_textlight): the haze between the eye and the
// text's middle (transmittance and in-scattered light) and the sun reaching
// it. A text is small and at one depth, so one value serves all its pixels,
// and every tile computes the same.
__device__ V3 g_ttr[MAX_TEXTS], g_tins[MAX_TEXTS], g_tsun[MAX_TEXTS];

// What hides a word or a light at a pixel. A pixel's first hit comes from one
// jittered sample, so testing only its own made the edge where terrain cuts a
// word a stair of whole pixels that changed from frame to frame. Where the
// first hits of the pixel and its 8 neighbours all lie on one side of the
// word's distance t, that side decides. Where they straddle it, the ground is
// marched up to t at four fixed points of the pixel, and the word is seen
// through the share of them that meet no ground: the same on every frame and
// every tile.
__device__ __forceinline__ V3 ray_dir(const GCam& c, float px, float py);
struct Occ {
  float d[9];  // first-hit distances, 1e9 where nothing is hit or only cloud over the sky
  bool cloud;  // the pixel's own first hit is a cloud (CLOUD_BIT)
  int X, Y;    // the pixel, whole-image
  float pix;
};
__device__ float occ_vis(const Occ& o, float t) {
  // a cloud in front of the overlay hides it, whatever the ground does
  if (o.cloud && o.d[4] < t) return 0.0f;
  int n = 0;
  for (int k = 0; k < 9; k++) n += o.d[k] >= t;
  if (n == 9) return 1.0f;
  if (n == 0) return 0.0f;
  const float ox[4] = {0.25f, 0.75f, 0.25f, 0.75f}, oy[4] = {0.25f, 0.25f, 0.75f, 0.75f};
  float cov = 0.0f;
  bool ground = false;
  for (int k = 0; k < 4; k++) {
    float th = march_terrain(cP.cam.pos, ray_dir(cP.cam, o.X + ox[k], o.Y + oy[k]), 0.0f, t, 260,
                             fmaxf(0.6f * o.pix, 0.0002f));
    cov += th >= 0.0f ? 0.0f : 0.25f;
    ground = ground || th >= 0.0f;
  }
  // no ground in front at the four points: the neighbours' ground is theirs
  return ground ? cov : 1.0f;
}

__device__ __forceinline__ V3 text_mid(const GText& g) {
  return g.center + g.right * (0.5f * g.width * g.height) + g.up * ((0.5f * (g.ylo + g.yhi)) * g.height);
}

// A ray against a text's plane: the distance along the ray and the point in
// em on the baseline frame. False when the ray runs along it or away.
__device__ bool text_plane(const GText& g, V3 o, V3 d, float* tp, float* x, float* y) {
  V3 n = cross(g.right, g.up);
  float den = dot(d, n);
  if (fabsf(den) < 1e-7f) return false;
  float t = dot(g.center - o, n) / den;
  if (t <= 0.0f) return false;
  V3 q = o + d * t - g.center;
  *tp = t;
  *x = dot(q, g.right) / g.height;
  *y = dot(q, g.up) / g.height;
  return true;
}

// Type (the clock in every style, and the lockup message): warm light in a
// plane facing the camera, attenuated and scattered by the haze in front of
// it, over a soft wide shade that keeps it readable over bright cloud. The
// clock is not occluded: it is drawn over whatever the pixel shows.
__device__ V3 draw_type(const GText& g, int gi, V3 o, V3 d, V3 base, float pix, const Occ& occ) {
  float tp, x, y;
  if (!text_plane(g, o, d, &tp, &x, &y)) return base;
  if (x < -0.6f || x > g.width + 0.6f || y < -0.6f || y > 1.4f) return base;
  float dist = sdf_dist(g, x, y);
  if (dist >= SDF_SPREAD - 1e-3f) return base;
  float vis = g.occlude ? occ_vis(occ, tp) : 1.0f;
  if (vis <= 0.0f) return base;
  V3 base0 = base;
  float fw = fmaxf(pix * tp / g.height, 1e-5f);  // a pixel in em
  float cov = sat(0.5f - dist / fw);
  V3 tr = g_ttr[gi], ins = g_tins[gi];
  float haze = 1.0f - (tr.x + tr.y + tr.z) * (1.0f / 3.0f);
  float out = fmaxf(dist, 0.0f);
  // The shade: near the letters, what lies behind is held below 0.17 of the
  // exposed range (bright cloud is darkened, dark sky and ground are left
  // alone), fading out over about 0.14 em.
  float sh = g.shade * g.alpha * __expf(-out * (1.0f / 0.14f));
  float lb = lum(base) * cP.exposure;
  if (lb > 0.17f) base = base * (1.0f - sh * (1.0f - 0.17f / lb));
  // the type's light is set against the frame's exposure, so it reads as
  // near white at any time of day
  V3 Le = g.color * (1.0f / cP.exposure);
  // its light scattered by the haze around the letters (none for the clock:
  // it is near, and a glow would cost it contrast), drawn toward the letters'
  // own color so it never lights a pixel past them, over about 0.12 em. Added
  // to what lay behind, with a falloff of 0.05 em and up to 0.63 of the type's
  // light, it drew a bright rim hugging each letter, which the encoder kept as
  // a hard outline.
  float glow = g.occlude ? __expf(-out * (1.0f / 0.12f)) * (0.03f + 0.25f * haze) : 0.0f;
  V3 L = ins + Le * tr;
  base = mix(base, L, cov * g.alpha);
  base = mix(base, L, sat(glow * g.alpha * (1.0f - cov)));
  return mix(base0, base, vis);
}

#define SMOKE_WRITE 2.2f   // em written per second
#define SMOKE_GROW 0.002f  // em a puff's radius grows per second
#define SMOKE_WIND_X 0.008f
#define SMOKE_WIND_Y 0.003f

__device__ __forceinline__ float hash01(uint32_t h) {
  h ^= h >> 16; h *= 0x7feb352dU; h ^= h >> 15; h *= 0x846ca68bU; h ^= h >> 16;
  return (h & 0xFFFFFF) * (1.0f / 16777216.0f);
}

// Skywriting: smoke puffs laid along each glyph's centreline, left to right
// at SMOKE_WRITE em/s. At the head a puff is the stroke's own width and dense;
// behind it each grows by SMOKE_GROW em/s (thinning, keeping its smoke),
// drifts with the wind and wanders on its own. A puff is a Gaussian blob, so
// its optical depth along the ray is closed form; it is lit by the sun with
// the clouds' scattering (several orders, through its own depth toward the
// sun) and by the sky.
__device__ V3 draw_smoke(const GText& g, int gi, V3 o, V3 d, V3 base, const Occ& occ) {
  V3 n = cross(g.right, g.up);
  float em = g.height;
  V3 oc = o - g.center;
  V3 ol = v3(dot(oc, g.right), dot(oc, g.up), dot(oc, n)) / em;
  V3 dl = v3(dot(d, g.right), dot(d, g.up), dot(d, n)) / em;
  if (fabsf(dl.z) < 1e-7f) return base;
  float t0 = -ol.z / dl.z;  // km to the plane
  if (t0 <= 0.0f) return base;
  float px = ol.x + dl.x * t0, py = ol.y + dl.y * t0;
  float wx = SMOKE_WIND_X * g.age + 0.6f, wy = SMOKE_WIND_Y * g.age + 0.6f;
  if (px < -0.6f || px > g.width + wx || py < -0.6f || py > 1.2f + wy) return base;
  float vis = g.occlude ? occ_vis(occ, t0) : 1.0f;
  if (vis <= 0.0f) return base;
  V3 dn = normalize(dl);
  float c = dot(d, cP.sun_dir);
  V3 Esun = g_tsun[gi];
  V3 amb = sky_lookup(v3(0, 1, 0)) * 0.8f;
  float tau = 0.0f;
  V3 Lw = v3(0.0f);
  for (int i = 0; i < g.len; i++) {
    unsigned char ch = g.ch[i];
    if (ch < 33 || ch > 126) continue;
    float adv = cSdf[ch - 32].advance;
    if (px < g.gx[i] - 0.5f || px > g.gx[i] + adv + wx || py > 1.2f + wy) continue;
    int k0 = cPuffStart[ch - 32], kn = cPuffCount[ch - 32];
    for (int k = 0; k < kn; k++) {
      const short* pf = cG.puffs + 3 * (k0 + k);
      float xs = g.gx[i] + pf[0] * (1.0f / 4096.0f), ys = pf[1] * (1.0f / 4096.0f);
      float a = g.age - xs / SMOKE_WRITE;  // seconds since the plane laid this puff
      if (a < 0.0f) continue;
      uint32_t hk = (uint32_t)(i * 977 + k * 131 + ch);
      float h1 = hash01(hk), h2 = hash01(hk ^ 0x9E37u), h3 = hash01(hk ^ 0x85EBu), h4 = hash01(hk ^ 0xC2B2u);
      float r0 = (0.6f * pf[2] * (1.0f / 4096.0f) + 0.01f) * (0.85f + 0.3f * h1);
      float r = r0 + SMOKE_GROW * a;
      float wander = 0.004f + 0.004f * a;
      V3 P = v3(xs + SMOKE_WIND_X * a + (h2 - 0.5f) * 2.0f * wander, ys + SMOKE_WIND_Y * a + (h3 - 0.5f) * 2.0f * wander,
                (h4 - 0.5f) * 0.6f * r);
      V3 w = P - ol;
      float tt = dot(w, dn);
      V3 cl = ol + dn * tt - P;
      float d2 = dot(cl, cl);
      if (d2 > 9.0f * r * r) continue;
      float A = 22.0f * powf(r0 / r, 2.2f) * (0.75f + 0.5f * hash01(hk ^ 0x27D4u));  // density at the centre, per em
      // billows: noise at the ray's closest point to the puff, moving with it
      V3 nq = (cl + P) * 6.0f + v3(h1, h2, h3) * 3.0f;
      float bil = cloud_tex(v3(nq.x * 0.13f, nq.y * 0.13f, nq.z * 0.13f + 0.01f * a));
      float ti = A * r * 1.7724539f * __expf(-d2 / (r * r)) * (0.35f + 1.3f * bil);
      float od_sun = 0.5f * A * r * 1.7724539f;
      float powder = 1.0f - 0.6f * __expf(-ti * 2.0f);
      V3 Lin = Esun * (cloud_scatter(c, od_sun) * 4.0f * PI_F * 0.55f * powder) + amb;
      Lw += Lin * ti;
      tau += ti;
    }
  }
  if (tau < 1e-4f) return base;
  float T = __expf(-tau * g.alpha);
  V3 Ls = Lw * ((1.0f - T) / tau);
  V3 tr = g_ttr[gi], ins = g_tins[gi];
  return mix(base, base * T + ins * (1.0f - T) + Ls * tr, vis);
}

// Landmark: the word as big solid letters standing on a ridge, extruded,
// lit by the sun (shadowed by terrain and clouds) and the sky, hidden by
// nearer terrain, behind the haze; at dusk a soft warm light along the edges
// of the faces. They cast their shadows on the terrain (landmark_vis).
__device__ V3 draw_landmark(const GText& g, int gi, V3 o, V3 d, V3 base, float pix, const Occ& occ) {
  V3 ol, dl;
  landmark_ray(g, o, d, &ol, &dl);
  float ta, tb;
  if (!landmark_box(g, ol, dl, &ta, &tb)) return base;
  if (g.occlude && occ_vis(occ, ta) <= 0.0f) return base;
  float t = ta, mind = 1e9f, tmin = ta;
  bool hit = false;
  for (int it = 0; it < 64 && t < tb; it++) {
    float fw = fmaxf(pix * t / g.height, 1e-5f);
    float dist = landmark_sdf(g, ol + dl * t);
    if (dist < mind) { mind = dist; tmin = t; }
    if (dist < 0.25f * fw) { hit = true; tmin = t; break; }
    t += fmaxf(dist, 0.1f * fw) * g.height;
  }
  float fw = fmaxf(pix * tmin / g.height, 1e-5f);
  float cov = hit ? 1.0f : sat(1.0f - mind / fw);
  if (cov <= 0.0f) return base;
  float vis = g.occlude ? occ_vis(occ, tmin) : 1.0f;
  if (vis <= 0.0f) return base;
  V3 q = ol + dl * tmin;
  const float h = 0.01f;
  V3 gl = v3(landmark_sdf(g, q + v3(h, 0, 0)) - landmark_sdf(g, q - v3(h, 0, 0)),
             landmark_sdf(g, q + v3(0, h, 0)) - landmark_sdf(g, q - v3(0, h, 0)),
             landmark_sdf(g, q + v3(0, 0, h)) - landmark_sdf(g, q - v3(0, 0, h)));
  V3 nl = normalize(gl + v3(0, 0, 1e-6f));
  V3 nz = cross(g.right, g.up);
  V3 nw = normalize(g.right * nl.x + g.up * nl.y + nz * nl.z);
  if (dot(nw, d) > 0.0f) nw = -nw;
  float ndl = fmaxf(dot(nw, cP.sun_dir), 0.0f);
  V3 amb = sky_lookup(v3(0, 1, 0)) * (0.35f + 0.35f * nw.y) + v3(0.02f, 0.025f, 0.02f) * (0.5f - 0.5f * nw.y);
  V3 L = v3(0.78f, 0.76f, 0.72f) * (g_tsun[gi] * (ndl / PI_F) + amb);  // painted white
  // dusk: a soft warm light along the edges of the faces
  float dusk = 1.0f - smoothstepf(0.03f, 0.3f, cP.sun_dir.y);
  float d2 = sdf_dist(g, q.x, q.y);
  if (fabsf(q.z) > 0.5f * LANDMARK_DEPTH - 0.02f) L = L + g.color * (dusk * __expf(fminf(d2, 0.0f) * (1.0f / 0.035f)));
  return mix(base, g_tins[gi] + L * g_ttr[gi], cov * g.alpha * vis);
}

__global__ void k_textlight() {
  int i = threadIdx.x;
  if (i >= cP.n_text) return;
  const GText& g = cP.text[i];
  V3 o = cP.cam.pos, m = text_mid(g);
  float dist = length(m - o);
  V3 tr;
  g_tins[i] = scatter(o, (m - o) / fmaxf(dist, 1e-6f), dist, 8, &tr);
  g_ttr[i] = tr;
  float vis = cP.sun_dir.y > -0.1f ? terrain_shadow(m, cP.sun_dir) * fmaxf(cloud_shadow(m, cP.sun_dir), 0.4f) : 0.0f;
  g_tsun[i] = sun_at(m) * vis;
}

// The clock, the newest word and light spheres, drawn per frame at the
// current t on top of the accumulated image. Exact (no sampling), so the same
// on every GPU. A word is hidden where the pixel's first hit (`depth`, from
// the frame's or the hold's first sample) is nearer than it is; the clock
// never is.
__device__ V3 overlay(V3 o, V3 d, V3 base, float pix, const Occ& occ) {
  // the words first, the clock (text 0) last, over everything
  for (int k = 1; cP.text_overlay && k <= cP.n_text; k++) {
    int i = k % cP.n_text;
    const GText& g = cP.text[i];
    if (g.alpha <= 0.0f || g.len == 0) continue;
    if (g.style == GTEXT_TYPE) base = draw_type(g, i, o, d, base, pix, occ);
    else if (g.style == GTEXT_SMOKE) base = draw_smoke(g, i, o, d, base, occ);
    else if (g.style == GTEXT_LANDMARK) base = draw_landmark(g, i, o, d, base, pix, occ);
  }
  for (int i = 0; i < cP.n_lights; i++) {
    const GLight& l = cP.lights[i];
    V3 oc = l.pos - o;
    float tc = dot(oc, d);
    if (tc <= 0.0f) continue;
    float d2 = fmaxf(dot(oc, oc) - tc * tc, 0.0f);
    float r = l.radius;
    float dd = sqrtf(d2);
    float fw = fmaxf(pix * tc, 1e-5f);
    float cov = sat((r - dd) / fw + 0.5f);
    float glow = __expf(-dd / (r * 3.0f)) * 0.6f + __expf(-dd / (r * 20.0f)) * 0.12f;
    if (cov < 1e-3f && glow < 1e-3f) continue;
    float vis = occ_vis(occ, tc);
    if (vis <= 0.0f) continue;
    V3 c = l.color * (14.0f * l.alpha * __expf(-tc * 0.018f));
    base = mix(base, c, cov * l.alpha * vis) + c * (glow * vis);
  }
  return base;
}

// ---------------------------------------------------------------- frame

__device__ __forceinline__ V3 ray_dir(const GCam& c, float px, float py) {
  float u = (px / cP.full_w) * 2.0f - 1.0f;
  float v = 1.0f - (py / cP.full_h) * 2.0f;
  return normalize(c.fwd + c.right * (u * c.tan_half * c.aspect) + c.up * (v * c.tan_half));
}

__device__ __forceinline__ float aces(float x) {
  return sat((x * (2.51f * x + 0.03f)) / (x * (2.43f * x + 0.59f) + 0.14f));
}
// ACES filmic: sRGB -> ACES input, the fitted RRT + ODT curve, back to sRGB
// (the published fit by Stephen Hill).
__device__ V3 aces_fitted(V3 c) {
  V3 a = v3(0.59719f * c.x + 0.35458f * c.y + 0.04823f * c.z, 0.07600f * c.x + 0.90834f * c.y + 0.01566f * c.z,
            0.02840f * c.x + 0.13383f * c.y + 0.83777f * c.z);
  auto fit = [](float v) { return (v * (v + 0.0245786f) - 0.000090537f) / (v * (0.983729f * v + 0.4329510f) + 0.238081f); };
  a = v3(fit(a.x), fit(a.y), fit(a.z));
  return v3(1.60475f * a.x - 0.53108f * a.y - 0.07367f * a.z, -0.10208f * a.x + 1.10813f * a.y - 0.00605f * a.z,
            -0.00327f * a.x - 0.07276f * a.y + 1.07602f * a.z);
}

__device__ __forceinline__ float srgb(float x) {
  return x <= 0.0031308f ? 12.92f * x : 1.055f * powf(x, 1.0f / 2.4f) - 0.055f;
}

__device__ __forceinline__ bool draws_here(uint32_t X, uint32_t Y) { return checker_draws(X, Y, cP.half, cP.parity); }

// A unit normal in one float: octahedral, 15 bits per axis (so the bits are
// never a NaN and survive any copy).
__device__ __forceinline__ float pack_nrm(V3 n) {
  float l1 = fabsf(n.x) + fabsf(n.y) + fabsf(n.z) + 1e-20f;
  float x = n.x / l1, z = n.z / l1;
  if (n.y < 0.0f) {
    float ox = (1.0f - fabsf(z)) * (x >= 0.0f ? 1.0f : -1.0f), oz = (1.0f - fabsf(x)) * (z >= 0.0f ? 1.0f : -1.0f);
    x = ox; z = oz;
  }
  uint32_t a = (uint32_t)__float2int_rn(sat(x * 0.5f + 0.5f) * 32767.0f), b = (uint32_t)__float2int_rn(sat(z * 0.5f + 0.5f) * 32767.0f);
  return __uint_as_float(a | (b << 15));
}
// A hit's packed normal for the guide buffers, with CLOUD_BIT set where a
// cloud covers the pixel (bit 30: the normal takes bits 0 to 29, k_resolve's
// guide puts water in bit 31).
#define CLOUD_BIT 0x40000000u
__device__ __forceinline__ float pack_hit_nrm(const Hit& h) {
  return __uint_as_float(__float_as_uint(pack_nrm(h.nrm)) | (h.cloud ? CLOUD_BIT : 0u));
}
__device__ __forceinline__ bool cloud_bit(float packed) { return (__float_as_uint(packed) & CLOUD_BIT) != 0u; }
__device__ __forceinline__ V3 unpack_nrm(float f) {
  uint32_t u = __float_as_uint(f);
  float x = (u & 32767u) * (2.0f / 32767.0f) - 1.0f, z = ((u >> 15) & 32767u) * (2.0f / 32767.0f) - 1.0f;
  float y = 1.0f - fabsf(x) - fabsf(z);
  if (y < 0.0f) {
    float ox = (1.0f - fabsf(z)) * (x >= 0.0f ? 1.0f : -1.0f), oz = (1.0f - fabsf(x)) * (z >= 0.0f ? 1.0f : -1.0f);
    x = ox; z = oz;
  }
  return normalize(v3(x, y, z));
}

// The drawn region's pixels a checkerboard frame does not draw: the ring
// entry for "no samples" (hit kind -1), which k_fill fills from neighbours.
__global__ void k_moving_skip(float4* ring, float2* ring_aux, float4* ring_g) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y * blockDim.y + threadIdx.y;
  if (i >= cP.ew || j >= cP.eh) return;
  if (draws_here((uint32_t)(cP.ex0 + i), (uint32_t)(cP.ey0 + j))) return;
  int idx = j * cP.ew + i;
  ring[idx] = make_float4(0.0f, 0.0f, 0.0f, 0.0f);
  ring_aux[idx] = make_float2(0.0f, -1.0f);
  ring_g[idx] = make_float4(1.0f, 1.0f, 1.0f, 0.0f);
}

// The first sample's eye-ray march of each drawn pixel (th, over the drawn
// region), in a kernel of its own: it needs 64 registers where the whole trace
// needs 128, so twice the warps share an SM and hide the noise table's
// latency. k_moving shades from it. The jitter is the first sample's, drawn
// from the same seed as k_moving's, so every sample is what one kernel drew.
__global__ void k_march(float* th) {
  int i, j;
  if (!checker_pixel(blockIdx.x * blockDim.x + threadIdx.x, blockIdx.y * blockDim.y + threadIdx.y, cP.ex0, cP.ey0, cP.ew,
                     cP.eh, cP.half, cP.parity, &i, &j))
    return;
  uint32_t X = (uint32_t)(cP.ex0 + i), Y = (uint32_t)(cP.ey0 + j);
  const GCam& cam = cP.cam;
  float pix = 2.0f * cam.tan_half / cP.full_h;
  Rng rng{hash4(X, Y, cP.seed, 0u)};
  float jx = rng.next(), jy = rng.next();
  th[j * cP.ew + i] = primary_march(cam.pos, ray_dir(cam, X + jx, Y + jy), pix);
}

// Draw this frame's samples over the drawn region (tile plus guard band) into
// the ring entry for the frame: the mean of `spp` samples seeded by (pixel,
// frame seed, s), the first sample's hit distance and kind. On a checkerboard
// frame a thread runs only for each drawn pixel (checker_pixel); k_moving_skip
// writes the rest. The first sample starts from k_march's distance. Eight
// blocks of 64 threads per SM keep it at 128 registers (out-of-line calls
// otherwise take it to 134 and seven blocks).
__global__ void __launch_bounds__(64, 8) k_moving(float4* ring, float2* ring_aux, float4* ring_g, const float* th) {
  int i, j;
  if (!checker_pixel(blockIdx.x * blockDim.x + threadIdx.x, blockIdx.y * blockDim.y + threadIdx.y, cP.ex0, cP.ey0, cP.ew,
                     cP.eh, cP.half, cP.parity, &i, &j))
    return;
  uint32_t X = (uint32_t)(cP.ex0 + i), Y = (uint32_t)(cP.ey0 + j);
  int idx = j * cP.ew + i;
  const GCam& cam = cP.cam;
  float pix = 2.0f * cam.tan_half / cP.full_h;
  V3 sum = v3(0.0f), asum = v3(0.0f);
  float depth = 1e9f, id = 0.0f, nrm = 0.0f;
  for (int s = 0; s < cP.spp; s++) {
    Rng rng{hash4(X, Y, cP.seed, (uint32_t)s)};
    float jx = rng.next(), jy = rng.next();
    Hit hh = trace(cam.pos, ray_dir(cam, X + jx, Y + jy), pix, rng, s == 0 ? th[idx] : -2.0f);
    if (!isfinite(hh.L.x + hh.L.y + hh.L.z)) { atomicAdd(&g_bad, 1u); hh.L = v3(0.0f); }
    sum += hh.L;
    asum += hh.alb;
    if (s == 0) { depth = hh.dist; id = hh.id; nrm = pack_hit_nrm(hh); }
  }
  sum = sum / (float)cP.spp;
  asum = asum / (float)cP.spp;
  ring[idx] = make_float4(sum.x, sum.y, sum.z, (float)cP.spp);
  ring_aux[idx] = make_float2(depth, id);
  ring_g[idx] = make_float4(asum.x, asum.y, asum.z, nrm);
}

// Hold: add samples sample_base.. to each pixel's sum, in order, so the sum
// after n samples does not depend on how frames split them; the ring entry for
// this frame is the hold's current average.
__global__ void k_hold(float4* hold_sum, float2* hold_aux, float4* hold_g, float4* ring, float2* ring_aux, float4* ring_g) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y * blockDim.y + threadIdx.y;
  if (i >= cP.ew || j >= cP.eh) return;
  uint32_t X = (uint32_t)(cP.ex0 + i), Y = (uint32_t)(cP.ey0 + j);
  const GCam& cam = cP.cam;
  float pix = 2.0f * cam.tan_half / cP.full_h;
  int idx = j * cP.ew + i;
  float4 acc = hold_sum[idx];
  float2 aux = hold_aux[idx];
  float4 ga = hold_g[idx];
  // A pixel's next sample index is its own count, so the sum after n samples
  // is the same however frames (and the checkerboard) split them.
  int base = (int)acc.w;
  bool draw = draws_here(X, Y);
  for (int s = 0; draw && s < cP.spp; s++) {
    int k = base + s;
    if (k >= HOLD_MAX_SAMPLES) break;
    Rng rng{hash4(X, Y, cP.seed, (uint32_t)k)};
    float jx = rng.next(), jy = rng.next();
    Hit hh = trace(cam.pos, ray_dir(cam, X + jx, Y + jy), pix, rng);
    if (!isfinite(hh.L.x + hh.L.y + hh.L.z)) { atomicAdd(&g_bad, 1u); hh.L = v3(0.0f); }
    acc.x += hh.L.x; acc.y += hh.L.y; acc.z += hh.L.z; acc.w += 1.0f;
    ga.x += hh.alb.x; ga.y += hh.alb.y; ga.z += hh.alb.z;
    if (k == 0) {
      aux = make_float2(hh.dist, hh.id);
      ga.w = pack_hit_nrm(hh);
    }
  }
  hold_sum[idx] = acc;
  hold_aux[idx] = aux;
  hold_g[idx] = ga;
  float inv = 1.0f / fmaxf(acc.w, 1.0f);
  ring[idx] = make_float4(acc.x * inv, acc.y * inv, acc.z * inv, acc.w);
  ring_aux[idx] = acc.w > 0.0f ? aux : make_float2(0.0f, -1.0f);
  ring_g[idx] = acc.w > 0.0f ? make_float4(ga.x * inv, ga.y * inv, ga.z * inv, ga.w) : make_float4(1.0f, 1.0f, 1.0f, 0.0f);
}

// Checkerboard frames: fill each pixel that has no samples (hit kind -1)
// from its 8 neighbours that do, at half their weight. Where a pair of
// opposite neighbours (left-right, up-down, or a diagonal) both drew and share
// a hit kind, the fill interpolates along the pair that differs least, so an
// edge (a silhouette against the sky) is continued along its own direction
// instead of being stepped. Otherwise it averages the neighbours of the first
// one's hit kind (left, right, up, down, then the diagonals). Only pixels of
// the drawn region whose neighbours all lie in it are ever read afterwards,
// and the image's edges are the same for every renderer, so the fill matches
// across tiles.
__global__ void k_fill(const float4* c, const float2* a, const float4* g, float4* co, float2* ao, float4* go) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y * blockDim.y + threadIdx.y;
  if (i >= cP.ew || j >= cP.eh) return;
  int idx = j * cP.ew + i;
  float2 me = a[idx];
  if (me.y >= 0.0f) {
    co[idx] = c[idx];
    ao[idx] = me;
    go[idx] = g[idx];
    return;
  }
  // the 4 edge neighbours first, then the 4 diagonal ones (a stride-4 frame
  // can leave a pixel with only a diagonal neighbour that drew); entries 2k
  // and 2k+1 are opposite each other
  const int dx[8] = {-1, 1, 0, 0, -1, 1, 1, -1}, dy[8] = {0, 0, -1, 1, -1, 1, -1, 1};
  float4 nc[8];
  float2 na[8];
  bool ok[8];
  for (int k = 0; k < 8; k++) {
    int ii = i + dx[k], jj = j + dy[k];
    ok[k] = false;
    if (ii < 0 || jj < 0 || ii >= cP.ew || jj >= cP.eh) continue;
    int nidx = jj * cP.ew + ii;
    na[k] = a[nidx];
    if (na[k].y < 0.0f) continue;
    nc[k] = c[nidx];
    ok[k] = true;
  }
  // the pair along the edge: both drew, same kind, least difference
  int best = -1;
  float bcost = 1e30f;
  for (int pr = 0; pr < 4; pr++) {
    int k0 = 2 * pr, k1 = k0 + 1;
    if (!ok[k0] || !ok[k1] || na[k0].y != na[k1].y) continue;
    float l0 = lum(v3(nc[k0].x, nc[k0].y, nc[k0].z)), l1 = lum(v3(nc[k1].x, nc[k1].y, nc[k1].z));
    float cost = fabsf(l0 - l1) / (l0 + l1 + 1e-4f);
    if (na[k0].x < 1e8f) cost += fabsf(na[k0].x - na[k1].x) / (na[k0].x + na[k1].x);
    if (cost < bcost) { bcost = cost; best = pr; }
  }
  float id = -1.0f, n = 0.0f, dsum = 0.0f, wsum = 0.0f, nrm = 0.0f;
  V3 col = v3(0.0f), alb = v3(0.0f);
  for (int k = 0; k < 8; k++) {
    if (!ok[k]) continue;
    if (best >= 0 && k / 2 != best) continue;
    if (id < 0.0f) id = na[k].y;
    if (na[k].y != id) continue;
    float4 gk = g[(j + dy[k]) * cP.ew + (i + dx[k])];
    if (n == 0.0f) nrm = gk.w;
    col += v3(nc[k].x, nc[k].y, nc[k].z);
    alb += v3(gk.x, gk.y, gk.z);
    wsum += nc[k].w;
    dsum += na[k].x;
    n += 1.0f;
  }
  if (n == 0.0f) {
    co[idx] = c[idx];
    ao[idx] = me;
    go[idx] = g[idx];
    return;
  }
  col = col / n;
  alb = alb / n;
  co[idx] = make_float4(col.x, col.y, col.z, 0.5f * wsum / n);
  ao[idx] = make_float2(dsum / n, id);
  go[idx] = make_float4(alb.x, alb.y, alb.z, nrm);
}

struct Ring {
  const float4* c[TEMPORAL_WINDOW];
  const float2* a[TEMPORAL_WINDOW];
  const float4* g[TEMPORAL_WINDOW];
};

// Resolve the tile's pixels. Moving: this frame's samples plus the previous
// frames' (up to TEMPORAL_WINDOW - 1 of them) reprojected through this pixel's
// first hit (a cloud, where it covers more than half the pixel). A previous
// frame's texel counts only where its hit kind matches, its distance agrees
// within 4% (on land and water), and the displacement is within `guard`
// pixels; the rule names whole-image pixels only, and every texel it can read
// lies in the drawn region, so the result is the same on every renderer that
// drew the same frames. Hold: the hold's average, with the motion output it
// started from blended in until HOLD_BLEND_OUT samples.
__global__ void k_resolve(float4* resolved, float4* resolved_g, float4* guide, const float4* hold_blend, const float4* hold_sum,
                          const float2* /*hold_aux*/, const float4* cur, const float2* cur_aux, const float4* cur_g, Ring hist) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y * blockDim.y + threadIdx.y;
  if (i >= cP.rw || j >= cP.rh) return;
  int X = cP.rx0 + i, Y = cP.ry0 + j;
  int eidx = (Y - cP.ey0) * cP.ew + (X - cP.ex0);
  int idx = j * cP.rw + i;
  const GCam& cam = cP.cam;
  V3 d0 = ray_dir(cam, X + 0.5f, Y + 0.5f);
  V3 color;
  float depth, wtot;
  float4 g0 = cur_g[eidx];
  V3 alb = v3(g0.x, g0.y, g0.z);
  if (cP.hold && hold_sum[eidx].w == 0.0f) {
    float4 c0 = cur[eidx];  // no samples here yet (checkerboard): the filled value
    color = v3(c0.x, c0.y, c0.z);
    wtot = c0.w;
  } else if (cP.hold) {
    float4 acc = hold_sum[eidx];
    float4 hb = hold_blend[idx];
    float m = fminf(hb.w, (float)TAA_MAX_HISTORY) * fmaxf(0.0f, 1.0f - acc.w / HOLD_BLEND_OUT);
    float inv = 1.0f / fmaxf(acc.w + m, 1e-6f);
    color = v3((acc.x + hb.x * m) * inv, (acc.y + hb.y * m) * inv, (acc.z + hb.z * m) * inv);
    wtot = acc.w + m;
  } else {
    float4 c0 = cur[eidx];
    float2 a0 = cur_aux[eidx];
    depth = a0.x;
    float id = a0.y;
    V3 sum = v3(c0.x, c0.y, c0.z) * c0.w;
    V3 asum = alb * c0.w;
    wtot = c0.w;
    // The sky: a cloud moves across it at its own speed, which reprojection
    // through the sky's (infinite) distance does not follow, so history is
    // clamped to the colors of this frame's 3 x 3 neighbourhood (those of the
    // same hit kind). A cloud over land or water is clamped the same way, and
    // its history is not held to the 4% distance rule: one sample's cloud
    // depth jitters by more than that, and at a cloud's edge the first hit
    // flips between the cloud and the ground behind it from frame to frame,
    // so the rule threw away the history of exactly the pixels that are
    // noisiest (on golden-hour clouds over terrain, 74% of the single-pixel
    // speckle was in the 7.5% of pixels that kept fewer than 8 frames).
    bool cloudy = cloud_bit(g0.w);
    bool clamp = id == 0.0f || cloudy;
    V3 lo = v3(1e30f), hi = v3(-1e30f);
    {
      for (int dy = -1; dy <= 1; dy++)
        for (int dx = -1; dx <= 1; dx++) {
          int xx = X + dx - cP.ex0, yy = Y + dy - cP.ey0;  // inside the drawn region (it ends at the image's edges)
          if (xx < 0 || yy < 0 || xx >= cP.ew || yy >= cP.eh) continue;
          int e = yy * cP.ew + xx;
          if (cur_aux[e].y != id) continue;
          float4 v = cur[e];
          lo = v3(fminf(lo.x, v.x), fminf(lo.y, v.y), fminf(lo.z, v.z));
          hi = v3(fmaxf(hi.x, v.x), fmaxf(hi.y, v.y), fmaxf(hi.z, v.z));
        }
    }
    for (int h = 0; h < TEMPORAL_WINDOW - 1; h++) {
      if (!hist.c[h]) continue;
      const GCam& pc = cP.hist_cam[h];
      V3 rel = depth < 1e8f ? (cam.pos + d0 * depth - pc.pos) : d0;
      float z = dot(rel, pc.fwd);
      if (z <= 1e-6f) continue;
      float sx = dot(rel, pc.right) / (z * pc.tan_half * pc.aspect);
      float sy = dot(rel, pc.up) / (z * pc.tan_half);
      float qx = (sx * 0.5f + 0.5f) * cP.full_w - 0.5f, qy = (0.5f - 0.5f * sy) * cP.full_h - 0.5f;
      if (!(fabsf(qx - X) <= cP.guard && fabsf(qy - Y) <= cP.guard)) continue;
      if (!(qx >= 0.0f && qy >= 0.0f && qx <= cP.full_w - 1.0f && qy <= cP.full_h - 1.0f)) continue;
      float expect = depth < 1e8f ? length(rel) : 1e9f;
      int ix = (int)floorf(qx), iy = (int)floorf(qy);
      float fx = qx - ix, fy = qy - iy;
      V3 hc = v3(0.0f), ha = v3(0.0f);
      float ws = 0.0f, wn = 1e9f;
      bool hc_cloud = false;
      for (int b = 0; b < 4; b++) {
        int xx = min(ix + (b & 1), cP.full_w - 1), yy = min(iy + (b >> 1), cP.full_h - 1);
        float w = ((b & 1) ? fx : 1.0f - fx) * ((b >> 1) ? fy : 1.0f - fy);
        if (w <= 0.0f) continue;
        int e = (yy - cP.ey0) * cP.ew + (xx - cP.ex0);
        float2 a = hist.a[h][e];
        if (a.y != id) continue;
        // in the sky (clear, or a cloud over it) any texel of the same kind
        // counts: a cloud's edge blends with the sky beside it instead of
        // dropping its history
        float4 hg = hist.g[h][e];
        bool hcloud = cloud_bit(hg.w);
        if (id != 0.0f && depth < 1e8f && !cloudy && !hcloud && fabsf(a.x - expect) > 0.04f * expect + 0.002f) continue;
        hc_cloud = hc_cloud || hcloud;
        float4 hv = hist.c[h][e];
        hc += v3(hv.x, hv.y, hv.z) * w;
        ha += v3(hg.x, hg.y, hg.z) * w;
        ws += w;
        wn = fminf(wn, hv.w);
      }
      if (ws < 0.3f) continue;
      if ((clamp || hc_cloud) && lo.x <= hi.x) {
        V3 m = hc / ws;
        hc = v3(clampf(m.x, lo.x, hi.x), clampf(m.y, lo.y, hi.y), clampf(m.z, lo.z, hi.z)) * ws;
      }
      float wf = fminf(wn, (float)TEMPORAL_FRAME_CAP);
      sum += hc * (wf / ws);
      asum += ha * (wf / ws);
      wtot += wf;
    }
    color = sum / wtot;
    alb = asum / wtot;
  }
  resolved[idx] = make_float4(color.x, color.y, color.z, fminf(wtot, (float)HOLD_MAX_SAMPLES));
  resolved_g[idx] = make_float4(alb.x, alb.y, alb.z, 0.0f);
  // the denoiser's guide: the first hit relative to the eye (0 for the sky
  // and for any cloud covering the pixel), its packed normal, bit 31 set on
  // water
  float2 a0 = cur_aux[eidx];
  V3 P = (a0.y != 0.0f && a0.x < 1e8f && !cloud_bit(g0.w)) ? d0 * a0.x : v3(0.0f);
  float n = __uint_as_float(__float_as_uint(g0.w) | (a0.y == 2.0f ? 0x80000000u : 0u));
  guide[idx] = make_float4(P.x, P.y, P.z, n);
}

// ---------------------------------------------------------------- denoiser
// An edge-aware a-trous wavelet filter over the resolved region (Dammertz et
// al. 2010; luminance stopping by the local variance as in SVGF, Schied et al.
// 2017). It filters the radiance divided by the albedo guide, so surface
// texture is put back after it unblurred. Edges stop it where the hit kind
// differs, a neighbour lies off this pixel's tangent plane (from the first
// hit's distance and normal), the normals differ, or the luminance differs by
// more than the noise. Every input is a whole-image pixel's, every pass reads
// only pixels whose own inputs lie in the resolved region (which reaches the
// filter's whole radius past the out region), so it matches across tiles.

// The geometric part of a neighbour's weight from two pixels' guides (k_resolve):
// hit kind, distance off this pixel's tangent plane (against the pixel
// footprint at that distance), normal. The sky and the clouds (P = 0) are one
// surface, which only the luminance stops: a cloud's depth from one sample
// varies by hundreds of metres between neighbours, against a footprint of
// metres, so a cloud over land held to its tangent plane was never filtered.
struct DnG {
  V3 P, N;
  float t;
  uint32_t water;
};
__device__ __forceinline__ DnG dn_g(float4 g) {
  DnG q;
  q.P = v3(g.x, g.y, g.z);
  q.t = length(q.P);
  q.water = __float_as_uint(g.w) >> 31;
  q.N = unpack_nrm(__uint_as_float(__float_as_uint(g.w) & 0x7FFFFFFFu));
  return q;
}
__device__ __forceinline__ float dn_geo(const DnG& p, float4 g, float dpx) {
  float t = sqrtf(g.x * g.x + g.y * g.y + g.z * g.z);
  if ((p.t == 0.0f) != (t == 0.0f)) return 0.0f;
  if (p.t == 0.0f) return 1.0f;
  if ((__float_as_uint(g.w) >> 31) != p.water) return 0.0f;
  float foot = p.t * (2.0f * cP.cam.tan_half / cP.full_h) * (1.0f + dpx);
  float pd = fabsf((g.x - p.P.x) * p.N.x + (g.y - p.P.y) * p.N.y + (g.z - p.P.z) * p.N.z);
  V3 qn = unpack_nrm(__uint_as_float(__float_as_uint(g.w) & 0x7FFFFFFFu));
  float nn = fmaxf(dot(qn, p.N), 0.0f);
  // ^8: the shading normal carries the terrain's detail normals, which turn by
  // tens of degrees from pixel to pixel on rock and snow; ^64 stopped the
  // filter at every such turn and left the samples there unfiltered, a
  // speckle along every shading edge
  nn *= nn; nn *= nn; nn *= nn;
  return __expf(-pd / (DENOISE_SIGMA_P * foot + 1e-6f)) * nn;
}
__device__ __forceinline__ V3 dn_demod(V3 c, float4 g) {
  return c / v3(fmaxf(g.x, 0.02f), fmaxf(g.y, 0.02f), fmaxf(g.z, 0.02f));
}

// Pass 0: E (radiance divided by the albedo guide) and the variance of its
// luminance over the 3 x 3 neighbourhood on the same surface.
__global__ void k_dn_pre(float4* out, const float4* resolved, const float4* rg, const float4* guide) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y * blockDim.y + threadIdx.y;
  if (i >= cP.rw || j >= cP.rh) return;
  int idx = j * cP.rw + i;
  float4 c = resolved[idx];
  V3 E = dn_demod(v3(c.x, c.y, c.z), rg[idx]);
  DnG p = dn_g(guide[idx]);
  float s1 = 0.0f, s2 = 0.0f, ws = 0.0f;
  for (int dy = -1; dy <= 1; dy++)
    for (int dx = -1; dx <= 1; dx++) {
      int ii = i + dx, jj = j + dy;
      if (ii < 0 || jj < 0 || ii >= cP.rw || jj >= cP.rh) continue;
      int n = jj * cP.rw + ii;
      float w = dn_geo(p, guide[n], sqrtf((float)(dx * dx + dy * dy)));
      if (w <= 1e-3f) continue;
      float4 cn = resolved[n];
      float l = lum(dn_demod(v3(cn.x, cn.y, cn.z), rg[n]));
      s1 += w * l;
      s2 += w * l * l;
      ws += w;
    }
  float m = s1 / fmaxf(ws, 1e-6f);
  float var = fmaxf(s2 / fmaxf(ws, 1e-6f) - m * m, 0.0f);
  out[idx] = make_float4(E.x, E.y, E.z, var);
}

// One a-trous pass at `step` pixels: a 3 x 3 B-spline kernel (1/4, 1/2, 1/4),
// edge-stopped; the variance is carried through as the weighted sum's (SVGF).
__global__ void k_dn_atrous(float4* out, const float4* in, const float4* guide, int step) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y * blockDim.y + threadIdx.y;
  if (i >= cP.rw || j >= cP.rh) return;
  int idx = j * cP.rw + i;
  float4 c = in[idx];
  DnG p = dn_g(guide[idx]);
  float lp = lum(v3(c.x, c.y, c.z));
  float sig = DENOISE_SIGMA_L * sqrtf(c.w) + 1e-4f * lp + 1e-7f;
  const float h[2] = {0.5f, 0.25f};
  V3 sum = v3(0.0f);
  float ws = 0.0f, vs = 0.0f;
  for (int dy = -1; dy <= 1; dy++)
    for (int dx = -1; dx <= 1; dx++) {
      int ii = i + dx * step, jj = j + dy * step;
      if (ii < 0 || jj < 0 || ii >= cP.rw || jj >= cP.rh) continue;
      int n = jj * cP.rw + ii;
      float4 cn = in[n];
      float w = h[abs(dx)] * h[abs(dy)];
      if (dx != 0 || dy != 0) {
        w *= dn_geo(p, guide[n], step * sqrtf((float)(dx * dx + dy * dy)));
        w *= __expf(-fabsf(lum(v3(cn.x, cn.y, cn.z)) - lp) / sig);
      }
      if (w <= 0.0f) continue;
      sum += v3(cn.x, cn.y, cn.z) * w;
      vs += w * w * cn.w;
      ws += w;
    }
  sum = sum / ws;
  out[idx] = make_float4(sum.x, sum.y, sum.z, vs / (ws * ws));
}

// Finish the out region (the tile plus the stream margin): where few samples
// are in (fast motion, a fresh renderer), the denoiser's output (k_dn_*); then
// the overlays, tone mapping and dither.
__global__ void k_finish(uint8_t* rgba, float4* hdr, const float4* resolved, const float2* aux, const float4* rg,
                         const float4* dn, const float4* cur_g) {
  int i = blockIdx.x * blockDim.x + threadIdx.x, j = blockIdx.y * blockDim.y + threadIdx.y;
  if (i >= cP.ow || j >= cP.oh) return;
  int X = cP.ox0 + i, Y = cP.oy0 + j;
  int idx = j * cP.ow + i;
  const GCam& cam = cP.cam;
  float pix = 2.0f * cam.tan_half / cP.full_h;
  V3 d0 = ray_dir(cam, X + 0.5f, Y + 0.5f);
  float4 c = resolved[(Y - cP.ry0) * cP.rw + (X - cP.rx0)];
  V3 color = v3(c.x, c.y, c.z);
  // where few samples are in, the denoiser's output (remodulated by the albedo guide)
  float strength = sat((DENOISE_HI - c.w) / (DENOISE_HI - DENOISE_LO));
  if (strength > 0.0f) {
    float4 e = dn[(Y - cP.ry0) * cP.rw + (X - cP.rx0)];
    float4 g = rg[(Y - cP.ry0) * cP.rw + (X - cP.rx0)];
    color = mix(color, v3(e.x, e.y, e.z) * v3(fmaxf(g.x, 0.02f), fmaxf(g.y, 0.02f), fmaxf(g.z, 0.02f)), strength);
  }
  Occ occ;  // clouds in the sky do not hide words; the image's edge repeats
  occ.X = X; occ.Y = Y; occ.pix = pix;
  occ.cloud = cloud_bit(cur_g[(Y - cP.ey0) * cP.ew + (X - cP.ex0)].w);
  for (int k = 0; k < 9; k++) {
    int xx = min(max(X + k % 3 - 1, 0), cP.full_w - 1), yy = min(max(Y + k / 3 - 1, 0), cP.full_h - 1);
    float2 na = aux[(yy - cP.ey0) * cP.ew + (xx - cP.ex0)];
    occ.d[k] = na.y == 0.0f ? 1e9f : na.x;
  }
  color = overlay(cam.pos, d0, color, pix, occ);
  // sun glare: the sun's disc spread by the eye and lens, scaled by how much
  // of the sun the camera sees (one value per frame), so it is the same on
  // every tile and tile edges match
  {
    float c = dot(d0, cP.sun_dir);
    float ang = acosf(clampf(c, -1.0f, 1.0f));
    V3 Es = sun_at(cam.pos) * g_sunvis;
    color += Es * (0.5f * __expf(-ang * (1.0f / 0.012f)) + 0.06f * __expf(-ang * (1.0f / 0.07f)) +
                   0.01f * __expf(-ang * (1.0f / 0.35f)));
  }
  hdr[idx] = make_float4(color.x, color.y, color.z, c.w);  // w: the samples resolved into the pixel (`quality --encode`)
  // tone map: ACES (fitted RRT + ODT), a warm/cool split, some colour back, a light vignette in
  // whole-image coordinates, sRGB, dither by whole-image pixel
  V3 t = color * cP.exposure;
  // lift the deepest shadows before the curve's toe crushes them: up to 1.5x
  // below about 0.03 of the exposed range, nothing above 0.2
  t = t * (1.0f + 0.5f * __expf(-lum(t) * (1.0f / 0.04f)));
  t = aces_fitted(t);
  float l = lum(t);
  t = t * mix(v3(0.97f, 0.99f, 1.05f), v3(1.04f, 1.0f, 0.95f), smoothstepf(0.1f, 0.7f, l));
  l = lum(t);
  t = v3(l) + (t - v3(l)) * 1.16f;  // the curve mutes colour: put it back
  float vx = (X + 0.5f) / cP.full_w - 0.5f, vy = (Y + 0.5f) / cP.full_h - 0.5f;
  t = t * (1.0f - 0.28f * (vx * vx + vy * vy));
  float dith = (u01(hash4((uint32_t)X, (uint32_t)Y, 0xD17Eu, 0u)) - 0.5f) * (1.0f / 255.0f);
  uint8_t* o = rgba + 4 * idx;
  o[0] = (uint8_t)(sat(srgb(sat(t.x)) + dith) * 255.0f + 0.5f);
  o[1] = (uint8_t)(sat(srgb(sat(t.y)) + dith) * 255.0f + 0.5f);
  o[2] = (uint8_t)(sat(srgb(sat(t.z)) + dith) * 255.0f + 0.5f);
  o[3] = 255;
}

// ---------------------------------------------------------------- scaling + NV12

__device__ V3 area_sample(const uint8_t* src, int sw, int sh, float x0, float y0, float x1, float y1) {
  V3 acc = v3(0.0f);
  float wsum = 0.0f;
  int ia = (int)floorf(x0), ib = min((int)ceilf(x1), sw), ja = (int)floorf(y0), jb = min((int)ceilf(y1), sh);
  for (int y = max(ja, 0); y < jb; y++) {
    float wy = fminf(y + 1.0f, y1) - fmaxf((float)y, y0);
    if (wy <= 0) continue;
    for (int x = max(ia, 0); x < ib; x++) {
      float wx = fminf(x + 1.0f, x1) - fmaxf((float)x, x0);
      if (wx <= 0) continue;
      const uint8_t* p = src + 4 * (y * sw + x);
      float w = wx * wy;
      acc += v3(p[0], p[1], p[2]) * w;
      wsum += w;
    }
  }
  return acc / fmaxf(wsum, 1e-6f);
}

// The source at (x, y) in pixel-centre coordinates (pixel i's centre is i),
// bilinear, edge pixels repeated.
__device__ V3 bilinear_sample(const uint8_t* src, int sw, int sh, float x, float y) {
  x = clampf(x, 0.0f, sw - 1.0f); y = clampf(y, 0.0f, sh - 1.0f);
  int ix = min((int)floorf(x), sw - 1), iy = min((int)floorf(y), sh - 1);
  int jx = min(ix + 1, sw - 1), jy = min(iy + 1, sh - 1);
  float fx = x - ix, fy = y - iy;
  auto px = [&](int xx, int yy) { const uint8_t* p = src + 4 * (yy * sw + xx); return v3(p[0], p[1], p[2]); };
  return mix(mix(px(ix, iy), px(jx, iy), fx), mix(px(ix, jy), px(jx, jy), fx), fy);
}

__global__ void k_nv12(const uint8_t* src, int sw, int sh, uint8_t* dst, size_t pitch, int dw, int dh, float fx0, float fy0,
                       float sc) {
  int bx = blockIdx.x * blockDim.x + threadIdx.x, by = blockIdx.y * blockDim.y + threadIdx.y;
  if (2 * bx >= dw || 2 * by >= dh) return;
  V3 rgb4[4];
  for (int k = 0; k < 4; k++) {
    int x = 2 * bx + (k & 1), y = 2 * by + (k >> 1);
    // the source box of this pixel, clamped into the source (edge pixels repeat)
    float x0 = fx0 + x * sc, y0 = fy0 + y * sc;
    if (sc < 1.0f) {
      // a stream taller than the drawn frame: interpolate between source
      // pixel centres (a box narrower than a source pixel picks one of them,
      // which magnified the frame into hard squares)
      rgb4[k] = bilinear_sample(src, sw, sh, x0 + 0.5f * sc - 0.5f, y0 + 0.5f * sc - 0.5f);
    } else {
      float x1 = x0 + sc, y1 = y0 + sc;
      x0 = clampf(x0, 0.0f, sw - 1.0f); y0 = clampf(y0, 0.0f, sh - 1.0f);
      x1 = clampf(x1, x0 + 0.5f, (float)sw); y1 = clampf(y1, y0 + 0.5f, (float)sh);
      rgb4[k] = area_sample(src, sw, sh, x0, y0, x1, y1);
    }
    // BT.709, limited range
    float Yv = 16.0f + (0.2126f * rgb4[k].x + 0.7152f * rgb4[k].y + 0.0722f * rgb4[k].z) * (219.0f / 255.0f);
    dst[y * pitch + x] = (uint8_t)clampf(Yv + 0.5f, 0.0f, 255.0f);
  }
  V3 m = (rgb4[0] + rgb4[1] + rgb4[2] + rgb4[3]) * 0.25f;
  float Cb = 128.0f + (-0.1146f * m.x - 0.3854f * m.y + 0.5f * m.z) * (224.0f / 255.0f);
  float Cr = 128.0f + (0.5f * m.x - 0.4542f * m.y - 0.0458f * m.z) * (224.0f / 255.0f);
  uint8_t* uv = dst + (size_t)dh * pitch + by * pitch + 2 * bx;
  uv[0] = (uint8_t)clampf(Cb + 0.5f, 0.0f, 255.0f);
  uv[1] = (uint8_t)clampf(Cr + 0.5f, 0.0f, 255.0f);
}

// ---------------------------------------------------------------- cloud volumes

__global__ void k_cloud_volume(cudaSurfaceObject_t out, bool detail) {
  int x = blockIdx.x * blockDim.x + threadIdx.x, y = blockIdx.y * blockDim.y + threadIdx.y, z = blockIdx.z;
  float v = detail ? cloud_detail_voxel(x, y, z) : cloud_voxel(x, y, z);
  surf3Dwrite((unsigned short)(v * 65535.0f + 0.5f), out, x * sizeof(unsigned short), y, z);
}
__global__ void k_cloud_map(cudaSurfaceObject_t out) {
  int x = blockIdx.x * blockDim.x + threadIdx.x, y = blockIdx.y * blockDim.y + threadIdx.y;
  V4 m = cloud_map_texel(x, y);
  surf2Dwrite(make_float4(m.x, m.y, m.z, m.w), out, x * sizeof(float4), y);
}

// ---------------------------------------------------------------- host

static std::vector<uint8_t> b64_decode(const char* in) {
  auto val = [](char c) -> int {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '+') return 62;
    if (c == '/') return 63;
    return -1;
  };
  std::vector<uint8_t> out;
  uint32_t acc = 0;
  int bits = 0;
  for (const char* p = in; *p; p++) {
    int v = val(*p);
    if (v < 0) continue;  // padding
    acc = (acc << 6) | (uint32_t)v;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      out.push_back((uint8_t)((acc >> bits) & 0xFF));
    }
  }
  return out;
}

Renderer::Renderer() {}
Renderer::~Renderer() {}

bool Renderer::init(std::string* err) {
  try {
    CK(cudaSetDevice(0));
    CK(cudaFree(0));
    CUcontext c = nullptr;
    if (cuCtxGetCurrent(&c) != CUDA_SUCCESS || !c) throw std::runtime_error("no current CUDA context");
    ctx_ = c;
    cudaDeviceProp prop;
    CK(cudaGetDeviceProperties(&prop, 0));
    gpu_name_ = prop.name;
    char bus[32] = {0};
    CK(cudaDeviceGetPCIBusId(bus, sizeof bus, 0));
    pci_bus_id_ = bus;
    cudaStream_t st;
    CK(cudaStreamCreateWithFlags(&st, cudaStreamNonBlocking));
    stream_ = st;
    cudaEvent_t e0, e1, e2, e3;
    CK(cudaEventCreate(&e0));
    CK(cudaEventCreate(&e1));
    CK(cudaEventCreate(&e2));
    CK(cudaEventCreate(&e3));
    ev0_ = e0;
    ev1_ = e1;
    evt0_ = e2;
    evt1_ = e3;

    // noise table, identical to the host's
    const HostNoise& hn = host_noise();
    CK(cudaMalloc(&noise_, sizeof(V4) * NOISE_N * NOISE_N));
    CK(cudaMemcpyAsync(noise_, hn.tab.data(), sizeof(V4) * NOISE_N * NOISE_N, cudaMemcpyHostToDevice, st));
    // font
    // Inter's signed distance atlas -> a 2D texture, bilinear, read as 0..1
    cudaTextureObject_t sdf_tex_ = 0;
    void* puffs_dev = nullptr;
    {
      std::vector<uint8_t> atlas = b64_decode(kSdfAtlasB64);
      if (atlas.size() != (size_t)SDF_ATLAS_W * SDF_ATLAS_H) throw std::runtime_error("font atlas has the wrong size");
      cudaChannelFormatDesc ad = cudaCreateChannelDesc<unsigned char>();
      cudaArray_t aarr;
      CK(cudaMallocArray(&aarr, &ad, SDF_ATLAS_W, SDF_ATLAS_H));
      CK(cudaMemcpy2DToArray(aarr, 0, 0, atlas.data(), SDF_ATLAS_W, SDF_ATLAS_W, SDF_ATLAS_H, cudaMemcpyHostToDevice));
      cudaResourceDesc ard = {};
      ard.resType = cudaResourceTypeArray;
      ard.res.array.array = aarr;
      cudaTextureDesc atd = {};
      atd.addressMode[0] = atd.addressMode[1] = cudaAddressModeClamp;
      atd.filterMode = cudaFilterModeLinear;
      atd.readMode = cudaReadModeNormalizedFloat;
      atd.normalizedCoords = 0;
      CK(cudaCreateTextureObject(&sdf_tex_, &ard, &atd, nullptr));
      CK(cudaMemcpyToSymbolAsync(cSdf, kSdfGlyphs, sizeof kSdfGlyphs, 0, cudaMemcpyHostToDevice, st));
      CK(cudaMemcpyToSymbolAsync(cPuffStart, kSdfPuffStart, sizeof kSdfPuffStart, 0, cudaMemcpyHostToDevice, st));
      CK(cudaMemcpyToSymbolAsync(cPuffCount, kSdfPuffCount, sizeof kSdfPuffCount, 0, cudaMemcpyHostToDevice, st));
      CK(cudaMalloc(&puffs_dev, sizeof kSdfPuffs));
      CK(cudaMemcpyAsync(puffs_dev, kSdfPuffs, sizeof kSdfPuffs, cudaMemcpyHostToDevice, st));
    }
    // transmittance
    CK(cudaMalloc(&trans_, sizeof(V4) * TRANS_W * TRANS_H));
    CK(cudaMalloc(&sky_, sizeof(V4) * SKY_W * SKY_H));
    k_transmittance<<<dim3((TRANS_W + 63) / 64, TRANS_H), 64, 0, st>>>((V4*)trans_);
    CK(cudaGetLastError());
    // the clouds' two volumes and map -> textures, filtered and wrapping
    auto cloud_texture = [&](cudaArray_t arr, cudaTextureReadMode mode, cudaSurfaceObject_t* surf) {
      cudaResourceDesc rd = {};
      rd.resType = cudaResourceTypeArray;
      rd.res.array.array = arr;
      CK(cudaCreateSurfaceObject(surf, &rd));
      cudaTextureDesc td = {};
      td.addressMode[0] = td.addressMode[1] = td.addressMode[2] = cudaAddressModeWrap;
      td.filterMode = cudaFilterModeLinear;
      td.readMode = mode;
      td.normalizedCoords = 1;
      cudaTextureObject_t t;
      CK(cudaCreateTextureObject(&t, &rd, &td, nullptr));
      return t;
    };
    Globals g{(const V4*)noise_, (const V4*)trans_, (const V4*)sky_};
    for (int i = 0; i < 2; i++) {
      cudaChannelFormatDesc cd = cudaCreateChannelDesc<unsigned short>();
      cudaArray_t arr;
      CK(cudaMalloc3DArray(&arr, &cd, make_cudaExtent(CLOUD_N, CLOUD_N, CLOUD_N), cudaArraySurfaceLoadStore));
      cudaSurfaceObject_t surf;
      (i ? g.cloud_detail : g.cloud) = cloud_texture(arr, cudaReadModeNormalizedFloat, &surf);
      k_cloud_volume<<<dim3(CLOUD_N / 16, CLOUD_N / 8, CLOUD_N), dim3(16, 8), 0, st>>>(surf, i == 1);
      CK(cudaGetLastError());
    }
    {
      cudaChannelFormatDesc cd = cudaCreateChannelDesc<float4>();
      cudaArray_t arr;
      CK(cudaMallocArray(&arr, &cd, CLOUD_MAP_N, CLOUD_MAP_N, cudaArraySurfaceLoadStore));
      cudaSurfaceObject_t surf;
      g.cloud_map = cloud_texture(arr, cudaReadModeElementType, &surf);
      k_cloud_map<<<dim3(CLOUD_MAP_N / 16, CLOUD_MAP_N / 8), dim3(16, 8), 0, st>>>(surf);
      CK(cudaGetLastError());
    }
    CK(cudaMemcpyToSymbolAsync(cG, &g, sizeof g, 0, cudaMemcpyHostToDevice, st));
    relief_alloc();
    g.relief_h = relief_tex_[0];
    g.relief_n = relief_tex_[1];
    g.relief_a = relief_tex_[2];
    g.sdf = sdf_tex_;
    g.puffs = (const short*)puffs_dev;
    CK(cudaMemcpyToSymbolAsync(cG, &g, sizeof g, 0, cudaMemcpyHostToDevice, st));
    CK(cudaStreamSynchronize(st));
  } catch (const std::exception& e) {
    *err = e.what();
    return false;
  }
  return true;
}

// The baked ground's textures: three arrays of RELIEF_LEVELS layers, and the scratch a bake uses.
void Renderer::relief_alloc() {
  for (int i = 0; i < 3; i++) {
    cudaChannelFormatDesc d = i == 0 ? cudaCreateChannelDesc<float2>() : cudaCreateChannelDescHalf4();
    cudaArray_t arr;
    CK(cudaMalloc3DArray(&arr, &d, make_cudaExtent(RELIEF_N, RELIEF_N, RELIEF_LEVELS),
                         cudaArrayLayered | cudaArraySurfaceLoadStore));
    cudaResourceDesc rd = {};
    rd.resType = cudaResourceTypeArray;
    rd.res.array.array = arr;
    cudaTextureDesc td = {};
    td.addressMode[0] = td.addressMode[1] = cudaAddressModeWrap;
    td.filterMode = cudaFilterModeLinear;
    td.readMode = cudaReadModeElementType;
    td.normalizedCoords = 1;
    cudaTextureObject_t t;
    CK(cudaCreateTextureObject(&t, &rd, &td, nullptr));
    relief_tex_[i] = t;
    cudaSurfaceObject_t s;
    CK(cudaCreateSurfaceObject(&s, &rd));
    relief_surf_[i] = s;
  }
  for (auto& p : relief_scratch_) CK(cudaMalloc(&p, sizeof(float4) * (RELIEF_N + 2) * (RELIEF_ROWS + 2)));
  for (auto& c : relief_at_) c = {INT_MIN, INT_MIN};
}

void Renderer::relief_bake(int level, int x0, int y0, int w, int h) {
  cudaStream_t st = (cudaStream_t)stream_;
  for (int y = 0; y < h; y += RELIEF_ROWS) {
    int n = std::min(RELIEF_ROWS, h - y);
    dim3 bs(8, 8);
    k_relief_ground<<<dim3((w + 9) / 8, (n + 9) / 8), bs, 0, st>>>((float4*)relief_scratch_[0], (float4*)relief_scratch_[1],
                                                                 level, x0, y0 + y, w, n);
    k_relief_surface<<<dim3((w + 7) / 8, (n + 7) / 8), bs, 0, st>>>(
        (const float4*)relief_scratch_[0], (const float4*)relief_scratch_[1], relief_surf_[0], relief_surf_[1],
        relief_surf_[2], level, x0, y0 + y, w, n);
    CK(cudaGetLastError());
  }
  stats_.relief_texels += (long long)w * h;
}

__global__ void k_relief_clear(cudaSurfaceObject_t sh, cudaSurfaceObject_t sn, cudaSurfaceObject_t sa, int level) {
  int x = (blockIdx.x * blockDim.x + threadIdx.x) * 8, y = blockIdx.y * blockDim.y + threadIdx.y;
  // far below any ground: nothing hits it, nothing is in its shadow
  surf2DLayeredwrite(make_float2(-50.0f, -50.0f), sh, x, y, level);
  surf2DLayeredwrite(half4_bits(0.0f, 0.0f, 0.4f, 0.0f), sn, x, y, level);
  surf2DLayeredwrite(half4_bits(0.1f, 0.1f, 0.1f, 1.0f), sa, x, y, level);
}

// The directions over the ground the whole image sees: around `mid`, up to `half` radians either
// side (PI_F: all of them, as when it looks down). Of the image and not of this tile: rays go on
// from what a tile sees to ground it does not (shadows, reflections, the sun's glare), and tiles
// that start together must have the same ground there.
struct ViewWedge {
  float mid = 0, half = PI_F;
};
static ViewWedge view_wedge(const FrameParams& p) {
  ViewWedge w;
  const GCam& c = p.cam;
  const float x0 = -1.05f, x1 = 1.05f, y0 = 1.05f, y1 = -1.05f;  // and the guard around it
  auto ray = [&](float u, float v) { return normalize(c.fwd + c.right * (u * c.tan_half * c.aspect) + c.up * (v * c.tan_half)); };
  V3 m = ray(0.5f * (x0 + x1), 0.5f * (y0 + y1));
  if (m.x * m.x + m.z * m.z < 0.1f) return w;
  float mid = atan2f(m.z, m.x), half = 0;
  for (int i = 0; i <= 8; i++)
    for (int j = 0; j <= 8; j++) {
      V3 d = ray(x0 + (x1 - x0) * i / 8.0f, y0 + (y1 - y0) * j / 8.0f);
      if (d.x * d.x + d.z * d.z < 0.1f) return w;
      half = fmaxf(half, fabsf(remainderf(atan2f(d.z, d.x) - mid, 2 * PI_F)));
    }
  w.mid = mid;
  w.half = fminf(half + 0.03f, PI_F);
  return w;
}

void Renderer::set_relief_per_frame(long long n) {
  relief_per_frame_ = n;
  relief_cold_.clear();
  for (auto& c : relief_at_) c = {INT_MIN, INT_MIN};
}

// Bring every level a frame reads around the camera: bake what came into range since the last frame.
void Renderer::relief_update(const FrameParams& p) {
  stats_.relief_texels = 0;
  auto cold = [&](auto drop) { relief_cold_.erase(std::remove_if(relief_cold_.begin(), relief_cold_.end(), drop), relief_cold_.end()); };
  auto floor_div = [](int a, int b) { return a >= 0 ? a / b : -((b - 1 - a) / b); };
  bool fresh = false;
  for (int l = p.relief_min; l <= p.relief_max; l++) {
    float s = relief_texel(l) * RELIEF_SNAP;
    int cx = (int)floorf(p.cam.pos.x / s + 0.5f) * RELIEF_SNAP, cy = (int)floorf(p.cam.pos.z / s + 0.5f) * RELIEF_SNAP;
    std::pair<int, int>& at = relief_at_[l];
    int x0 = cx - RELIEF_N / 2, y0 = cy - RELIEF_N / 2;
    long long dx = (long long)cx - at.first, dy = (long long)cy - at.second;
    if (std::llabs(dx) >= RELIEF_N || std::llabs(dy) >= RELIEF_N) {
      if (relief_per_frame_ > 0) {
        cold([&](const ReliefBlock& b) { return b.level == l; });
        k_relief_clear<<<dim3(RELIEF_N / 16, RELIEF_N / 16), dim3(16, 16), 0, (cudaStream_t)stream_>>>(relief_surf_[0], relief_surf_[1], relief_surf_[2], l);
        for (int y = floor_div(y0, RELIEF_BLOCK); y * RELIEF_BLOCK < y0 + RELIEF_N; y++)
          for (int x = floor_div(x0, RELIEF_BLOCK); x * RELIEF_BLOCK < x0 + RELIEF_N; x++) relief_cold_.push_back({l, x, y});
        fresh = true;
      } else {
        relief_bake(l, x0, y0, RELIEF_N, RELIEF_N);
      }
    } else {
      int ax = (int)std::llabs(dx), ay = (int)std::llabs(dy);
      if (ax) relief_bake(l, dx > 0 ? x0 + RELIEF_N - ax : x0, y0, ax, RELIEF_N);
      if (ay) relief_bake(l, dx < 0 ? x0 + ax : x0, dy > 0 ? y0 + RELIEF_N - ay : y0, RELIEF_N - ax, ay);
    }
    at = {cx, cy};
  }
  if (relief_cold_.empty()) return;
  // The part of a block still in range, baked together with the ones after it in its row.
  auto bake = [&](std::vector<ReliefBlock>& v) {
    std::sort(v.begin(), v.end(), [](const ReliefBlock& a, const ReliefBlock& b) {
      return std::tie(a.level, a.y, a.x) < std::tie(b.level, b.y, b.x);
    });
    for (size_t i = 0, j; i < v.size(); i = j) {
      for (j = i + 1; j < v.size() && v[j].level == v[i].level && v[j].y == v[i].y && v[j].x == v[j - 1].x + 1;) j++;
      int X0 = relief_at_[v[i].level].first - RELIEF_N / 2, Y0 = relief_at_[v[i].level].second - RELIEF_N / 2;
      int x0 = std::max(v[i].x * RELIEF_BLOCK, X0), x1 = std::min((v[j - 1].x + 1) * RELIEF_BLOCK, X0 + RELIEF_N);
      int y0 = std::max(v[i].y * RELIEF_BLOCK, Y0), y1 = std::min((v[i].y + 1) * RELIEF_BLOCK, Y0 + RELIEF_N);
      if (x0 < x1 && y0 < y1) relief_bake(v[i].level, x0, y0, x1 - x0, y1 - y0);
    }
  };
  ViewWedge w = view_wedge(p);
  auto seen = [&](const ReliefBlock& b) {
    float s = relief_texel(b.level), size = RELIEF_BLOCK * s;
    float x = (b.x + 0.5f) * size - p.cam.pos.x, z = (b.y + 0.5f) * size - p.cam.pos.z;
    float d = sqrtf(x * x + z * z), r = 0.7072f * size + 2 * s;
    if (d - r > RELIEF_REACH * s) return false;  // past the distance this level is read to
    return d <= r || fabsf(remainderf(atan2f(z, x) - w.mid, 2 * PI_F)) <= w.half + asinf(r / d);
  };
  std::vector<ReliefBlock> now;
  auto first = [&](const ReliefBlock& b) { return b.level >= p.relief_min && b.level <= p.relief_max && seen(b); };
  for (const ReliefBlock& b : relief_cold_)
    if (first(b)) now.push_back(b);
  cold(first);
  // of the rest, the coarse levels first: they hold the mountains that cast the long shadows
  if (fresh) std::stable_sort(relief_cold_.begin(), relief_cold_.end(), [](const ReliefBlock& a, const ReliefBlock& b) { return a.level < b.level; });
  if (!fresh)
    for (long long n = 0; !relief_cold_.empty() && n < relief_per_frame_; n += RELIEF_BLOCK * RELIEF_BLOCK) {
      now.push_back(relief_cold_.back());
      relief_cold_.pop_back();
    }
  bake(now);
}

double Renderer::drawn_pixels(const Tile& t) const {
  int g = (int)ceilf(GUARD_FRAC * t.full_h) + 2 + DENOISE_R + margin_;
  return (double)(t.w + 2 * g) * (t.h + 2 * g);
}

void Renderer::set_margin(int m) {
  if (m == margin_) return;
  margin_ = m;
  have_tile_ = false;  // regions change: reallocate on the next frame
}

void Renderer::ensure_buffers(const Tile& t) {
  if (have_tile_ && t.w == tile_.w && t.h == tile_.h && t.full_w == tile_.full_w && t.full_h == tile_.full_h &&
      t.x0 == tile_.x0 && t.y0 == tile_.y0)
    return;
  // Regions, each inside the image (a tile may overhang it by its rounding
  // pixel; the regions then keep the tile):
  //   out      = tile + margin_      finished, tone-mapped, what streams encode
  //   resolved = out + DENOISE_R     temporal resolve, read by the finishing filter
  //   drawn    = resolved + g + 2    samples; reprojection taps reach g + 1 past resolved
  auto grow = [&](int x0, int y0, int x1, int y1, int m, int* a0, int* b0, int* a1, int* b1) {
    *a0 = std::max(0, x0 - m); *b0 = std::max(0, y0 - m);
    *a1 = std::max(std::min(t.full_w, x1 + m), x1); *b1 = std::max(std::min(t.full_h, y1 + m), y1);
  };
  int g = (int)ceilf(GUARD_FRAC * t.full_h);
  int ox0, oy0, ox1, oy1, rx0, ry0, rx1, ry1, ex0, ey0, ex1, ey1;
  grow(t.x0, t.y0, t.x0 + t.w, t.y0 + t.h, margin_, &ox0, &oy0, &ox1, &oy1);
  grow(ox0, oy0, ox1, oy1, DENOISE_R, &rx0, &ry0, &rx1, &ry1);
  grow(rx0, ry0, rx1, ry1, g + 2, &ex0, &ey0, &ex1, &ey1);
  size_t no = (size_t)(ox1 - ox0) * (oy1 - oy0);
  size_t nr = (size_t)(rx1 - rx0) * (ry1 - ry0);
  size_t ne = (size_t)(ex1 - ex0) * (ey1 - ey0);
  cudaFree(rgba_); cudaFree(hdr_); cudaFree(display_); cudaFree(hold_blend_);
  cudaFree(hold_sum_); cudaFree(hold_aux_);
  for (int i = 0; i < TEMPORAL_WINDOW; i++) { cudaFree(ring_[i]); cudaFree(ring_aux_[i]); cudaFree(ring_g_[i]); }
  cudaFree(fill_c_); cudaFree(fill_a_); cudaFree(fill_g_); cudaFree(hold_g_); cudaFree(display_g_); cudaFree(th_);
  CK(cudaMalloc(&th_, ne * sizeof(float)));
  cudaFree(dn_[0]); cudaFree(dn_[1]); cudaFree(dn_gp_);
  CK(cudaMalloc(&dn_gp_, nr * sizeof(float4)));
  CK(cudaMalloc(&fill_c_, ne * sizeof(float4)));
  CK(cudaMalloc(&fill_a_, ne * sizeof(float2)));
  CK(cudaMalloc(&fill_g_, ne * sizeof(float4)));
  CK(cudaMalloc(&hold_g_, ne * sizeof(float4)));
  CK(cudaMalloc(&display_g_, nr * sizeof(float4)));
  CK(cudaMalloc(&dn_[0], nr * sizeof(float4)));
  CK(cudaMalloc(&dn_[1], nr * sizeof(float4)));
  CK(cudaMalloc(&rgba_, no * 4));
  CK(cudaMalloc(&hdr_, no * sizeof(float4)));
  CK(cudaMalloc(&display_, nr * sizeof(float4)));
  CK(cudaMalloc(&hold_blend_, nr * sizeof(float4)));
  CK(cudaMalloc(&hold_sum_, ne * sizeof(float4)));
  CK(cudaMalloc(&hold_aux_, ne * sizeof(float2)));
  for (int i = 0; i < TEMPORAL_WINDOW; i++) {
    CK(cudaMalloc(&ring_[i], ne * sizeof(float4)));
    CK(cudaMalloc(&ring_aux_[i], ne * sizeof(float2)));
    CK(cudaMalloc(&ring_g_[i], ne * sizeof(float4)));
  }
  tile_ = t;
  ex0_ = ex0; ey0_ = ey0; ew_ = ex1 - ex0; eh_ = ey1 - ey0; guard_ = g;
  rx0_ = rx0; ry0_ = ry0; rw_ = rx1 - rx0; rh_ = ry1 - ry0;
  ox0_ = ox0; oy0_ = oy0; ow_ = ox1 - ox0; oh_ = oy1 - oy0;
  have_tile_ = true;
  reset_history();
}

void Renderer::reset_history() {
  for (int i = 0; i < TEMPORAL_WINDOW; i++) ring_slot_[i] = LLONG_MIN;
  hold_key_ = 0;
  hold_n_ = 0;
  hold_frames_ = 0;
  if (!have_tile_) return;
  size_t nr = (size_t)rw_ * rh_;
  CK(cudaMemsetAsync(display_, 0, nr * sizeof(float4), (cudaStream_t)stream_));
}

void Renderer::render(const Scene& s, const Tile& tile, double t, bool accumulate, int spp) {
  ensure_buffers(tile);
  cudaStream_t st = (cudaStream_t)stream_;
  uint64_t key = 0;
  bool held = false;
  FrameParams p = build_frame(s, tile, t, &key, &held);
  CK(cudaEventRecord((cudaEvent_t)ev0_, st));
  relief_update(p);
  const bool was_cold = relief_was_cold_, cold = !relief_cold_.empty();
  relief_was_cold_ = cold;
  // Under 0.5 samples per drawn pixel, draw a checkerboard: one sample on
  // half the pixels per frame, or on a quarter under 0.3. (A checkerboard
  // frame is noisier, which costs bits and seams in the encoder, so wall tiles
  // stay at one or more samples on every pixel.)
  // A hold keeps the budget it started with, so its samples per frame and
  // its quality stay fixed while it accumulates (a budget change takes
  // effect in holds at the next hold).
  bool new_hold = accumulate && held && key != hold_key_;
  if (new_hold) hold_budget_ = budget_;
  double budget = (accumulate && held) ? hold_budget_ : budget_;
  int stride = checker_ > 0 ? checker_ : 1;
  int hq = quality_ >= 0 ? quality_ : 0;
  if (spp <= 0) {
    double per_px = budget / drawn_pixels(tile);
    if (checker_ < 0) stride = stride_for(per_px);
    spp = stride > 1 ? 1 : (int)std::lround(per_px);
    if (quality_ < 0) hq = (stride == 1 && per_px >= HQ_SPP) ? 1 : 0;
  }
  spp = spp < 1 ? 1 : spp > 64 ? 64 : spp;
  p.hq = hq;
  p.text_overlay = text_overlay_ ? 1 : 0;
  stats_.hq = hq != 0;
  bool half = stride > 1;
  p.spp = spp;
  p.half = stride;
  p.ex0 = ex0_; p.ey0 = ey0_; p.ew = ew_; p.eh = eh_; p.guard = guard_;
  p.rx0 = rx0_; p.ry0 = ry0_; p.rw = rw_; p.rh = rh_;
  p.ox0 = ox0_; p.oy0 = oy0_; p.ow = ow_; p.oh = oh_;
  size_t nr = (size_t)rw_ * rh_, ne = (size_t)ew_ * eh_;
  long long k = std::llround(t * fps_);
  int ri = (int)(((k % TEMPORAL_WINDOW) + TEMPORAL_WINDOW) % TEMPORAL_WINDOW);
  p.parity = (int)(k & 3);
  if (!accumulate) {
    held = false;
    p.hold = 0;
    reset_history();
  } else if (held) {
    // what missing ground shades is not final: the hold starts over on each frame drawn without it,
    // and on the first one drawn with all of it
    if (new_hold || cold || was_cold) {
      CK(cudaMemsetAsync(hold_sum_, 0, ne * sizeof(float4), st));
      CK(cudaMemsetAsync(hold_aux_, 0, ne * sizeof(float2), st));
      CK(cudaMemsetAsync(hold_g_, 0, ne * sizeof(float4), st));
      CK(cudaMemcpyAsync(hold_blend_, display_, nr * sizeof(float4), cudaMemcpyDeviceToDevice, st));
      hold_key_ = key;
      hold_frames_ = 0;
    }
    // the fewest samples any pixel has before this frame (each pixel draws
    // every frame, or every other frame on a checkerboard)
    long long before = (hold_frames_ / stride) * (long long)spp;
    p.sample_base = (int)std::min<long long>(before, HOLD_MAX_SAMPLES);
    hold_frames_++;
    long long after = (hold_frames_ / stride) * (long long)spp;
    hold_n_ = (int)std::min<long long>(after, HOLD_MAX_SAMPLES);
  } else {
    hold_key_ = 0;
    hold_n_ = 0;
    hold_frames_ = 0;
  }
  // previous frames k-1 .. k-W+1 that this renderer drew
  Ring ring;
  for (int h = 0; h < TEMPORAL_WINDOW - 1; h++) {
    long long kk = k - 1 - h;
    int r = (int)(((kk % TEMPORAL_WINDOW) + TEMPORAL_WINDOW) % TEMPORAL_WINDOW);
    bool have = accumulate && !held && ring_slot_[r] == kk;
    ring.c[h] = have ? (const float4*)ring_[r] : nullptr;
    ring.a[h] = have ? (const float2*)ring_aux_[r] : nullptr;
    ring.g[h] = have ? (const float4*)ring_g_[r] : nullptr;
    if (have) p.hist_cam[h] = ring_cam_[r];
  }
  CK(cudaMemcpyToSymbolAsync(cP, &p, sizeof p, 0, cudaMemcpyHostToDevice, st));
  k_sky<<<dim3(SKY_W / 64, SKY_H), 64, 0, st>>>((V4*)sky_);
  k_sunvis<<<1, 1, 0, st>>>();
  k_textlight<<<1, MAX_TEXTS, 0, st>>>();
  unsigned int zero = 0;
  CK(cudaMemcpyToSymbolAsync(g_bad, &zero, sizeof zero, 0, cudaMemcpyHostToDevice, st));
  dim3 bs(8, 8);
  CK(cudaEventRecord((cudaEvent_t)evt0_, st));
  if (held && p.sample_base < HOLD_MAX_SAMPLES) {
    k_hold<<<dim3((ew_ + 7) / 8, (eh_ + 7) / 8), bs, 0, st>>>((float4*)hold_sum_, (float2*)hold_aux_, (float4*)hold_g_,
                                                               (float4*)ring_[ri], (float2*)ring_aux_[ri], (float4*)ring_g_[ri]);
  } else if (!held) {
    // a thread per drawn pixel (checker.h)
    int mw = checker_threads_w(ew_, stride), mh = checker_threads_h(eh_, stride);
    if (stride > 1)
      k_moving_skip<<<dim3((ew_ + 7) / 8, (eh_ + 7) / 8), bs, 0, st>>>((float4*)ring_[ri], (float2*)ring_aux_[ri],
                                                                         (float4*)ring_g_[ri]);
    k_march<<<dim3((mw + 7) / 8, (mh + 7) / 8), bs, 0, st>>>((float*)th_);
    k_moving<<<dim3((mw + 7) / 8, (mh + 7) / 8), bs, 0, st>>>((float4*)ring_[ri], (float2*)ring_aux_[ri], (float4*)ring_g_[ri],
                                                              (const float*)th_);
  }
  CK(cudaGetLastError());
  CK(cudaEventRecord((cudaEvent_t)evt1_, st));
  if (half && !(held && p.sample_base >= HOLD_MAX_SAMPLES)) {
    k_fill<<<dim3((ew_ + 7) / 8, (eh_ + 7) / 8), bs, 0, st>>>((const float4*)ring_[ri], (const float2*)ring_aux_[ri],
                                                               (const float4*)ring_g_[ri], (float4*)fill_c_, (float2*)fill_a_,
                                                               (float4*)fill_g_);
    CK(cudaGetLastError());
    std::swap(ring_[ri], fill_c_);
    std::swap(ring_aux_[ri], fill_a_);
    std::swap(ring_g_[ri], fill_g_);
  }
  k_resolve<<<dim3((rw_ + 7) / 8, (rh_ + 7) / 8), bs, 0, st>>>(
      (float4*)display_, (float4*)display_g_, (float4*)dn_gp_, (const float4*)hold_blend_, (const float4*)hold_sum_,
      (const float2*)hold_aux_, (const float4*)ring_[ri], (const float2*)ring_aux_[ri], (const float4*)ring_g_[ri], ring);
  CK(cudaGetLastError());
  {
    dim3 gr((rw_ + 7) / 8, (rh_ + 7) / 8);
    k_dn_pre<<<gr, bs, 0, st>>>((float4*)dn_[0], (const float4*)display_, (const float4*)display_g_, (const float4*)dn_gp_);
    for (int it = 0; it < DENOISE_PASSES; it++)
      k_dn_atrous<<<gr, bs, 0, st>>>((float4*)dn_[(it + 1) & 1], (const float4*)dn_[it & 1], (const float4*)dn_gp_, 1 << it);
    CK(cudaGetLastError());
  }
  k_finish<<<dim3((ow_ + 7) / 8, (oh_ + 7) / 8), bs, 0, st>>>((uint8_t*)rgba_, (float4*)hdr_, (const float4*)display_,
                                                              (const float2*)ring_aux_[ri], (const float4*)display_g_,
                                                              (const float4*)dn_[DENOISE_PASSES & 1], (const float4*)ring_g_[ri]);
  CK(cudaGetLastError());
  CK(cudaEventRecord((cudaEvent_t)ev1_, st));
  CK(cudaEventSynchronize((cudaEvent_t)ev1_));
  float ms = 0;
  cudaEventElapsedTime(&ms, (cudaEvent_t)ev0_, (cudaEvent_t)ev1_);
  stats_.render_ms = ms;
  float tms = 0;
  cudaEventElapsedTime(&tms, (cudaEvent_t)evt0_, (cudaEvent_t)evt1_);
  stats_.trace_ms = tms;
  CK(cudaMemcpyFromSymbol(&stats_.bad_samples, g_bad, sizeof(unsigned int)));
  stats_.spp = (held && p.sample_base >= HOLD_MAX_SAMPLES) ? 0 : spp;
  stats_.half = stride;
  stats_.hold = held;
  stats_.hold_samples = held ? hold_n_ : 0;
  if (accumulate) {
    // A saturated hold draws nothing new; its ring entry still holds the
    // hold's average from an earlier frame, so mark it for this slot too by
    // copying (cheap, and only while saturated).
    if (held && p.sample_base >= HOLD_MAX_SAMPLES) {
      int prev = -1;
      for (int i = 0; i < TEMPORAL_WINDOW; i++)
        if (ring_slot_[i] != LLONG_MIN && (prev < 0 || ring_slot_[i] > ring_slot_[prev])) prev = i;
      if (prev >= 0 && prev != ri) {
        CK(cudaMemcpyAsync(ring_[ri], ring_[prev], ne * sizeof(float4), cudaMemcpyDeviceToDevice, st));
        CK(cudaMemcpyAsync(ring_aux_[ri], ring_aux_[prev], ne * sizeof(float2), cudaMemcpyDeviceToDevice, st));
        CK(cudaMemcpyAsync(ring_g_[ri], ring_g_[prev], ne * sizeof(float4), cudaMemcpyDeviceToDevice, st));
        CK(cudaStreamSynchronize(st));
      }
    }
    ring_slot_[ri] = k;
    ring_cam_[ri] = p.cam;
  }
}

void Renderer::download_rgba(std::vector<uint8_t>* out) const {
  out->resize((size_t)tile_.w * tile_.h * 4);
  CK(cudaMemcpy2D(out->data(), (size_t)tile_.w * 4,
                  (const uint8_t*)rgba_ + ((size_t)(tile_.y0 - oy0_) * ow_ + (tile_.x0 - ox0_)) * 4, (size_t)ow_ * 4,
                  (size_t)tile_.w * 4, tile_.h, cudaMemcpyDeviceToHost));
}
void Renderer::download_hdr(std::vector<float>* out) const {
  out->resize((size_t)tile_.w * tile_.h * 4);
  CK(cudaMemcpy2D(out->data(), (size_t)tile_.w * 16,
                  (const uint8_t*)hdr_ + ((size_t)(tile_.y0 - oy0_) * ow_ + (tile_.x0 - ox0_)) * 16, (size_t)ow_ * 16,
                  (size_t)tile_.w * 16, tile_.h, cudaMemcpyDeviceToHost));
}

void Renderer::to_nv12(void* dst, size_t pitch, int dw, int dh, int sx0, int sy0, int sfull_h) {
  cudaStream_t st = (cudaStream_t)stream_;
  // stream pixel (u, v) covers whole-image stream pixels [sx0+u, sx0+u+1); in
  // this renderer's grid that is scale times as many, offset by the out region
  double scale = (double)tile_.full_h / sfull_h;
  float fx0 = (float)(sx0 * scale - ox0_), fy0 = (float)(sy0 * scale - oy0_);
  dim3 bs(16, 8), gs((dw / 2 + 15) / 16, (dh / 2 + 7) / 8);
  k_nv12<<<gs, bs, 0, st>>>((const uint8_t*)rgba_, ow_, oh_, (uint8_t*)dst, pitch, dw, dh, fx0, fy0, (float)scale);
  CK(cudaGetLastError());
  CK(cudaStreamSynchronize(st));
}

void Renderer::sync() { CK(cudaStreamSynchronize((cudaStream_t)stream_)); }

void* Renderer::alloc_nv12(int w, int h, size_t* pitch) {
  void* p = nullptr;
  CK(cudaMallocPitch(&p, pitch, (size_t)w, (size_t)h * 3 / 2));
  CK(cudaMemset2D(p, *pitch, 0, (size_t)w, (size_t)h * 3 / 2));
  return p;
}
void Renderer::free_dev(void* p) { cudaFree(p); }
void Renderer::bind_thread() { cudaSetDevice(0); }
