// The per-pixel arithmetic of the resolve and the denoiser, shared by the GPU and the host tests:
// the packed normal and its bits, which samples may share a pixel's albedo, and the filter's
// weights. The kernels that run it over an image are in render.cu.
#pragma once
#include <cstring>
#include "params.h"
#include "vec.h"

HD uint32_t bits_of(float f) {
#ifdef __CUDA_ARCH__
  return __float_as_uint(f);
#else
  uint32_t u;
  memcpy(&u, &f, 4);
  return u;
#endif
}
HD float of_bits(uint32_t u) {
#ifdef __CUDA_ARCH__
  return __uint_as_float(u);
#else
  float f;
  memcpy(&f, &u, 4);
  return f;
#endif
}
HD float dn_exp(float x) {
#ifdef __CUDA_ARCH__
  return __expf(x);
#else
  return expf(x);
#endif
}

// A packed normal takes bits 0 to 29 (pack_nrm). Beside it, for a hit or a pixel of the ring:
#define CLOUD_BIT 0x40000000u  // a cloud covers the pixel
#define MIXED_BIT 0x80000000u  // its samples hit different kinds (mixes)
// and in the denoiser's guide:
#define ALONE_BIT 0x40000000u  // a mixed pixel: the filter neither changes it nor reads it
#define WATER_BIT 0x80000000u

HD bool cloud_bit(float packed) { return (bits_of(packed) & CLOUD_BIT) != 0u; }
HD bool mixed_bit(float packed) { return (bits_of(packed) & MIXED_BIT) != 0u; }
HD float with_mixed(float packed, bool mixed) { return mixed ? of_bits(bits_of(packed) | MIXED_BIT) : packed; }

HD V3 unpack_nrm(float f) {
  uint32_t u = bits_of(f);
  float x = (u & 32767u) * (2.0f / 32767.0f) - 1.0f, z = ((u >> 15) & 32767u) * (2.0f / 32767.0f) - 1.0f;
  float y = 1.0f - fabsf(x) - fabsf(z);
  if (y < 0.0f) {
    float ox = (1.0f - fabsf(z)) * (x >= 0.0f ? 1.0f : -1.0f), oz = (1.0f - fabsf(x)) * (z >= 0.0f ? 1.0f : -1.0f);
    x = ox; z = oz;
  }
  return normalize(v3(x, y, z));
}

// Whether two samples of one pixel, of hit kinds `ida` and `idb` (Hit::id), have no albedo in
// common. The filter works on light divided by albedo. Forest is a few hundredths and water and
// sky are 1, so the mean colour of the two over their mean albedo is the light on neither. Such a
// pixel took the light of the land beside it times that mean albedo, ten times too bright. Two
// clouds are one surface whatever lies behind them. A kind below 0 is no sample, which mixes with
// nothing.
HD bool mixes(float ida, bool cloud_a, float idb, bool cloud_b) {
  if (ida < 0.0f || idb < 0.0f) return false;
  return ida != idb && !(cloud_a && cloud_b);
}

// A resolved pixel's kind beside its albedo, for the hold that starts from it: the hit kind, plus 4
// for a cloud and 8 for a mixed pixel; -1 for no sample.
HD float pixel_kind(float id, float packed) {
  if (id < 0.0f) return -1.0f;
  return id + (cloud_bit(packed) ? 4.0f : 0.0f) + (mixed_bit(packed) ? 8.0f : 0.0f);
}
HD bool mixes_pixel(float id, float packed, float kind) {
  if (kind < 0.0f) return false;
  int k = (int)kind;
  return (k & 8) || mixes(id, cloud_bit(packed), (float)(k & 3), (k & 4) != 0);
}

// The denoiser's guide: the first hit from the eye, 0 for the sky and for any cloud covering the
// pixel, and the packed normal `nrm` with the guide's bits.
HD V4 dn_guide(V3 d0, float depth, float id, float nrm) {
  V3 P = (id != 0.0f && depth < 1e8f && !cloud_bit(nrm)) ? d0 * depth : v3(0.0f);
  uint32_t n = bits_of(nrm) & ~(CLOUD_BIT | MIXED_BIT);
  return v4(P.x, P.y, P.z, of_bits(n | (mixed_bit(nrm) ? ALONE_BIT : 0u) | (id == 2.0f ? WATER_BIT : 0u)));
}

// The geometric part of a neighbour's weight from two pixels' guides:
// hit kind, distance off this pixel's tangent plane (against the pixel
// footprint at that distance), normal. The sky and the clouds (P = 0) are one
// surface, which only the luminance stops: a cloud's depth from one sample
// varies by hundreds of metres between neighbours, against a footprint of
// metres, so a cloud over land held to its tangent plane was never filtered.
struct DnG {
  V3 P, N;
  float t;
  uint32_t water;
  bool alone;
};
HD DnG dn_g(V4 g) {
  DnG q;
  q.P = v3(g.x, g.y, g.z);
  q.t = length(q.P);
  q.water = bits_of(g.w) >> 31;
  q.alone = (bits_of(g.w) & ALONE_BIT) != 0u;
  q.N = unpack_nrm(g.w);
  return q;
}
// `pix` is a pixel's width at distance 1, `dpx` the neighbour's distance in pixels.
HD float dn_geo(const DnG& p, V4 g, float dpx, float pix) {
  if (p.alone || (bits_of(g.w) & ALONE_BIT)) return 0.0f;
  float t = sqrtf(g.x * g.x + g.y * g.y + g.z * g.z);
  if ((p.t == 0.0f) != (t == 0.0f)) return 0.0f;
  if (p.t == 0.0f) return 1.0f;
  if ((bits_of(g.w) >> 31) != p.water) return 0.0f;
  float foot = p.t * pix * (1.0f + dpx);
  float pd = fabsf((g.x - p.P.x) * p.N.x + (g.y - p.P.y) * p.N.y + (g.z - p.P.z) * p.N.z);
  V3 qn = unpack_nrm(g.w);
  float nn = fmaxf(dot(qn, p.N), 0.0f);
  // ^8: the shading normal carries the terrain's detail normals, which turn by
  // tens of degrees from pixel to pixel on rock and snow; ^64 stopped the
  // filter at every such turn and left the samples there unfiltered, a
  // speckle along every shading edge
  nn *= nn; nn *= nn; nn *= nn;
  return dn_exp(-pd / (DENOISE_SIGMA_P * foot + 1e-6f)) * nn;
}

// The light on a pixel from its colour and albedo, and back.
HD V3 dn_albedo(V3 a) { return vmax(a, 0.02f); }
HD V3 dn_demod(V3 c, V3 albedo) { return c / dn_albedo(albedo); }
HD V3 dn_remod(V3 e, V3 albedo) { return e * dn_albedo(albedo); }

// How much two luminances may differ within the noise, and a neighbour's weight from it.
HD float dn_sigma(float lp, float var) { return DENOISE_SIGMA_L * sqrtf(var) + 1e-4f * lp + 1e-7f; }
HD float dn_lum(float l, float lp, float sig) { return dn_exp(-fabsf(l - lp) / sig); }
