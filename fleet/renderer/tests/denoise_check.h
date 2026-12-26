// The denoiser at an edge between two kinds (src/denoise.h): a pixel whose samples hit both must
// not come out brighter, or darker, than both of its sides. The passes here are k_dn_pre and
// k_dn_atrous (render.cu) over a small image, on the same functions.
#pragma once
#include <algorithm>
#include <string>
#include <vector>

#include "../src/denoise.h"
#include "check.h"

namespace denoise {
const int W = 33, H = 24, EDGE = 12;
const V3 D0 = v3(0, -0.02f, -1.0f);

struct Side {
  const char* name;
  float id;
  bool cloud;
  float dist, albedo, light;  // its colour is albedo * light
};
struct Px {
  V3 c, a, e;
  float var;
  V4 g;
};

// Rows above EDGE see `up` only, rows below it `down` only, and the row itself both: `first` is
// what a pixel's first sample hit. Three samples a pixel, each with 30% noise; `hold` puts the
// second kind in the motion a hold starts from instead of in the hold's own samples.
inline void edge(const Side& up, const Side& down, bool hold) {
  std::vector<Px> im(W * H);
  Rng rng{hash4(3, 1, 4, 1)};
  for (int j = 0; j < H; j++)
    for (int i = 0; i < W; i++) {
      V3 c = v3(0.0f), a = v3(0.0f);
      const Side* first = nullptr;
      float n = 0.0f;
      int kinds = 0, motion = 0;
      for (int s = 0; s < 3; s++) {
        const Side& q = j < EDGE ? up : j > EDGE ? down : ((i + s) % 3 ? up : down);
        c += v3(q.albedo * q.light * (0.7f + 0.6f * rng.next())) / 3.0f;
        a += v3(q.albedo) / 3.0f;
        float packed = of_bits(0x1FFFBFFFu | (q.cloud ? CLOUD_BIT : 0u));  // straight up
        if (!first) { first = &q; n = packed; }
        (hold && &q != first ? motion : kinds) |= seen(q.id, q.cloud);
      }
      Px& p = im[j * W + i];
      p.c = c; p.a = a; p.e = dn_demod(c, a);
      p.g = dn_guide(D0, first->dist, first->id, n, kinds | motion);
    }
  // the relative spread of the light along a row
  auto spread = [&](int j) {
    float s1 = 0, s2 = 0;
    for (int i = 0; i < W; i++) { float l = lum(im[j * W + i].e); s1 += l / W; s2 += l * l / W; }
    return sqrtf(fmaxf(s2 - s1 * s1, 0.0f)) / s1;
  };
  const int away[2] = {EDGE - 6, EDGE + 6};
  const float before[2] = {spread(away[0]), spread(away[1])};
  const float pix = 0.001f;
  auto each = [&](int i, int j, int step, auto f) {
    for (int dy = -1; dy <= 1; dy++)
      for (int dx = -1; dx <= 1; dx++) {
        int x = i + dx * step, y = j + dy * step;
        if (x >= 0 && y >= 0 && x < W && y < H) f(im[y * W + x], dx, dy, step * sqrtf((float)(dx * dx + dy * dy)));
      }
  };
  for (int j = 0; j < H; j++)
    for (int i = 0; i < W; i++) {
      Px& p = im[j * W + i];
      DnG g = dn_g(p.g);
      float s1 = 0, s2 = 0, ws = 0;
      each(i, j, 1, [&](const Px& q, int, int, float d) {
        float w = dn_geo(g, q.g, d, pix), l = lum(dn_demod(q.c, q.a));
        s1 += w * l; s2 += w * l * l; ws += w;
      });
      float m = s1 / fmaxf(ws, 1e-6f);
      p.var = fmaxf(s2 / fmaxf(ws, 1e-6f) - m * m, 0.0f);
    }
  for (int it = 0; it < DENOISE_PASSES; it++) {
    std::vector<Px> out = im;
    for (int j = 0; j < H; j++)
      for (int i = 0; i < W; i++) {
        const Px& p = im[j * W + i];
        DnG g = dn_g(p.g);
        float lp = lum(p.e), sig = dn_sigma(lp, p.var), ws = 0, vs = 0;
        V3 sum = v3(0.0f);
        each(i, j, 1 << it, [&](const Px& q, int dx, int dy, float d) {
          float w = (dx ? 0.25f : 0.5f) * (dy ? 0.25f : 0.5f);
          if (dx || dy) w *= dn_geo(g, q.g, d, pix) * dn_lum(lum(q.e), lp, sig);
          sum += q.e * w; vs += w * w * q.var; ws += w;
        });
        out[j * W + i].e = sum / ws;
        out[j * W + i].var = vs / (ws * ws);
      }
    im = out;
  }
  float hi = 0, lo = 1e9f, top = 0, bottom = 1e9f;  // the sides' range, noise and all; the edge's
  for (int j = 0; j < H; j++)
    for (int i = 0; i < W; i++) {
      const Px& p = im[j * W + i];
      float l = lum(dn_remod(p.e, p.a));
      if (j == EDGE) { top = std::max(top, l); bottom = std::min(bottom, l); }
      else { hi = std::max(hi, lum(p.c)); lo = std::min(lo, lum(p.c)); }
    }
  CHECK(top <= hi * 1.02f && bottom >= lo * 0.98f, "%s over %s%s: the edge is %.3f to %.3f, its sides %.3f to %.3f", up.name, down.name,
        hold ? ", from the motion before a hold" : "", bottom, top, lo, hi);
  for (int k = 0; k < 2; k++) {
    int alone = 0;
    for (int i = 0; i < W; i++) alone += (bits_of(im[away[k] * W + i].g.w) & ALONE_BIT) != 0u;
    float after = spread(away[k]);
    CHECK(alone == 0 && after < 0.5f * before[k], "%s over %s%s: the row in the %s is filtered: spread %.3f to %.3f, %d pixels left out", up.name,
          down.name, hold ? ", from the motion before a hold" : "", k ? down.name : up.name, before[k], after, alone);
  }
}

// Three samples of a pixel: whether it is marked must not depend on their order, for every kind with
// and without a cloud. The pixel is marked when two of them have no albedo in common. The set goes
// through its packed float between two samples, as a hold keeps it from frame to frame.
struct Seen {
  float id;
  bool cloud;
};
inline bool marked(const Seen* s, const int* at) {
  float p = pack_kinds(s[at[0]].id, 0);
  for (int k = 0; k < 3; k++) p = pack_kinds(first_kind(p), all_kinds(p) | seen(s[at[k]].id, s[at[k]].cloud));
  return first_kind(p) == s[at[0]].id && mixes(all_kinds(p));
}
inline void orders() {
  auto differ = [](Seen a, Seen b) { return a.id != b.id && !(a.cloud && b.cloud); };
  const int order[6][3] = {{0, 1, 2}, {0, 2, 1}, {1, 0, 2}, {1, 2, 0}, {2, 0, 1}, {2, 1, 0}};
  const char* kind[3] = {"sky", "land", "water"};
  int wrong = 0;
  for (int c = 0; c < 6 * 6 * 6; c++) {
    Seen s[3];
    for (int k = 0, r = c; k < 3; k++, r /= 6) s[k] = {(float)(r % 3), r % 6 >= 3};
    const bool want = differ(s[0], s[1]) || differ(s[0], s[2]) || differ(s[1], s[2]);
    for (auto& o : order) {
      if (marked(s, o) == want) continue;
      if (wrong++ >= 4) continue;
      for (int k = 0; k < 3; k++) fprintf(stderr, "%s%s %s", k ? ", " : "", s[o[k]].cloud ? "clouded" : "clear", kind[(int)s[o[k]].id]);
      fprintf(stderr, ": %s\n", want ? "not marked" : "marked");
    }
  }
  CHECK(wrong == 0, "a pixel's mark does not depend on the order of its samples: %d of 1296 orders wrong", wrong);
}

inline void check() {
  orders();
  const Side forest{"forest", 1, false, 3.0f, 0.05f, 1.2f}, snow{"snow", 1, false, 3.0f, 0.85f, 1.2f},
      water{"water", 2, false, 3.0f, 1.0f, 0.05f}, bright{"bright water", 2, false, 3.0f, 1.0f, 0.4f},
      sky{"sky", 0, false, 1e9f, 1.0f, 0.3f}, dusk{"dusk sky", 0, false, 1e9f, 1.0f, 0.04f};
  // a cloud at half the light of the ground, over the sky and over the land
  const Side cloud{"cloud", 0, true, 5.0f, 1.0f, 0.5f}, veiled{"clouded land", 1, true, 2.0f, 0.9f, 0.55f};
  for (bool hold : {false, true}) {
    for (const Side& land : {forest, snow})
      for (const Side& o : {water, bright, sky, dusk, cloud}) edge(o, land, hold), edge(land, o, hold);
    for (const Side& o : {water, bright})
      for (const Side& p : {sky, dusk, cloud, veiled}) edge(p, o, hold);
    edge(cloud, veiled, hold);
  }
  // -1 is no sample: it mixes with nothing, and a pixel without one says so
  const float none = pack_kinds(-1, seen(-1, false));
  CHECK(none == -1.0f && first_kind(none) == -1.0f && all_kinds(none) == 0 && !mixes(all_kinds(none) | seen(1, false)),
        "a pixel without a sample is not mixed (%.0f)", none);
}
}  // namespace denoise
