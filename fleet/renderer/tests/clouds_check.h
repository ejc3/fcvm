// The cloud march (src/clouds.h) drawn on the host: a band of a view around the horizon,
// against a reference that samples the same clouds every 50 m.
#pragma once
#include <cmath>
#include <thread>
#include <vector>
#include "../src/params.h"
#include "../src/scene.h"
#include "../src/world.h"
#include "check.h"

#define __device__
#define __forceinline__ inline
#define __noinline__
#define __expf expf
namespace clouds {
inline FrameParams cP;
struct Tables {
  const V4* noise;
};
inline Tables cG;
inline std::vector<float> volume;
inline int cloud_n();
// The GPU's lookup: trilinear between voxel centres, wrapping.
inline float cloud_tex(V3 q) {
  const int n = cloud_n();
  auto split = [n](float x, int* i) {
    x = (x - floorf(x)) * n - 0.5f;
    *i = (int)floorf(x);
    return x - *i;
  };
  int i, j, k;
  float fx = split(q.x, &i), fy = split(q.y, &j), fz = split(q.z, &k);
  auto at = [&](int x, int y, int z) { return volume[((z & (n - 1)) * n + (y & (n - 1))) * n + (x & (n - 1))]; };
  auto row = [&](int y, int z) { return mixf(at(i, y, z), at(i + 1, y, z), fx); };
  return mixf(mixf(row(j, k), row(j + 1, k), fy), mixf(row(j, k + 1), row(j + 1, k + 1), fy), fz);
}
#include "../src/clouds.h"
inline int cloud_n() { return CLOUD_N; }
// The lights are constant: the test looks at where the march finds cloud.
inline V3 sky_lookup(V3) { return v3(1.0f); }
inline V3 sun_at(V3) { return cP.sun_e; }

// The light that gets through the clouds along a ray, sampled every 50 m, and how far off
// half of it is gone.
inline float reference(V3 o, V3 d, float* at) {
  const float ds = 0.05f;
  float T = 1.0f;
  *at = 1e9f;
  for (float s = 0.5f * ds; s < 45.0f && T > 0.01f; s += ds) {
    T *= expf(-cloud_density(o + d * s, true) * ds);
    if (T < 0.5f && *at > 1e8f) *at = s;
  }
  return T;
}

inline void run() {
  volume.resize(CLOUD_N * CLOUD_N * CLOUD_N);
  // most of this test's time, so eight threads fill it
  std::vector<std::thread> fill;
  for (int part = 0; part < 8; part++)
    fill.emplace_back([part] {
      for (int z = part; z < CLOUD_N; z += 8)
        for (int y = 0; y < CLOUD_N; y++)
          for (int x = 0; x < CLOUD_N; x++) volume[(z * CLOUD_N + y) * CLOUD_N + x] = cloud_voxel(x, y, z);
    });
  for (std::thread& t : fill) t.join();
  cG.noise = host_noise().tab.data();
  // 300 m above the cloud base, with a large cloud ahead that reaches from high in the view to
  // below the horizon
  const double at = 2235524.0;  // the clouds drift with the scene's time
  Scene s = default_scene();
  s.loop_s = 0;
  Keyframe k{};
  k.t = at;
  k.pos[0] = -35.2; k.pos[1] = 3.0; k.pos[2] = -68.7;
  k.look[0] = -33.8; k.look[1] = 2.3; k.look[2] = -81.2;
  k.fov_deg = 60;
  s.camera = {k};
  WeatherKey fair{};
  fair.cover = 0.6;
  s.weather = {fair};
  uint64_t key;
  bool held;
  const int W = 240, H = 135, Y0 = 30, Y1 = 67;  // the horizon is at row 63
  cP = build_frame(s, tile_geometry(Rect{}, 16.0 / 9.0, H), at, &key, &held);
  const V3 o = cP.cam.pos;
  std::vector<float> T(W * H, 1.0f), ref(W * H, 1.0f), far(W * H, 1e9f);
  for (int y = Y0; y < Y1; y++)
    for (int x = 0; x < W; x++) {
      float u = (x + 0.5f) / W * 2.0f - 1.0f, v = 1.0f - (y + 0.5f) / H * 2.0f;
      V3 d = normalize(cP.cam.fwd + cP.cam.right * (u * cP.cam.tan_half * cP.cam.aspect) + cP.cam.up * (v * cP.cam.tan_half));
      T[y * W + x] = march_clouds(o, d, 1e9f, 40, u01(hash_u32(y * W + x)), false).T;
      ref[y * W + x] = reference(o, d, &far[y * W + x]);
    }
  // Where the reference finds no cloud in a pixel or its eight neighbours, the march may still
  // catch the thin edge of one (up to 3% of the light here). A sample taken in the wrong place
  // takes all of the light, which shows as a black dot.
  const float CLEAR = 0.9f;
  int clear = 0, dark = 0, cloudy = 0, missed = 0;
  float darkest = 1.0f;
  for (int y = Y0 + 1; y < Y1 - 1; y++)
    for (int x = 1; x < W - 1; x++) {
      bool none = true, solid = true;
      for (int b = 0; b < 9; b++) {
        int e = (y + b / 3 - 1) * W + x + b % 3 - 1;
        none = none && ref[e] > 0.99f;
        solid = solid && ref[e] < 0.02f && far[e] < 7.0f;
      }
      float t = T[y * W + x];
      if (none) { clear++; dark += t < CLEAR; darkest = std::min(darkest, t); }
      if (solid) { cloudy++; missed += t > 0.5f; }
    }
  fprintf(stderr, "clouds: %d clear pixels, the darkest lets %.3f through; %d pixels of near cloud, %d missed\n", clear, darkest, cloudy, missed);
  CHECK(clear > 500 && dark == 0, "%d of %d pixels with no cloud in or beside them are darker than their neighbours (the darkest lets %.3f of the light through)", dark, clear, darkest);
  CHECK(cloudy > 1000 && missed * 100 <= cloudy, "the march misses the cloud in %d of %d pixels inside one less than 7 km off", missed, cloudy);
}
}  // namespace clouds
#undef __device__
#undef __forceinline__
#undef __noinline__
#undef __expf
