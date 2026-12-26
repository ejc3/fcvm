// The GPU side: path tracer, accumulation, tone mapping, scaling to NV12.
#pragma once
#include <stdint.h>

#include <string>
#include <utility>
#include <vector>

#include "params.h"
#include "relief.h"
#include "scene.h"

struct RenderStats {
  float render_ms = 0;  // last frame: trace + accumulate + tone map
  float trace_ms = 0;   // of which the samples themselves (the part that scales with the budget)
  int spp = 0;          // samples drawn per pixel in the last frame
  int hold_samples = 0; // samples accumulated in the current hold (0 while moving)
  bool hold = false;
  unsigned int bad_samples = 0;  // non-finite samples dropped in the last frame (should be 0)
  int half = 1;          // checkerboard stride: 1 every pixel drew, 2 half, 4 a quarter
  long long relief_texels = 0;  // ground texels baked for the last frame
  bool hq = false;       // the frame took the high-quality path
};

class Renderer {
 public:
  Renderer();
  ~Renderer();
  // Creates the CUDA context and the tables. Returns false with a message.
  bool init(std::string* err);
  // Pixel-samples spent per frame (drawn pixels x samples); spp = budget / pixels, 1..64.
  void set_budget(double pixel_samples) { budget_ = pixel_samples; }
  // Frames are drawn at t = k / fps; the history ring is indexed by k.
  void set_fps(int fps) { fps_ = fps; }
  // Pixels drawn per frame for a tile (the tile plus its guard band, before
  // clipping to the image), so the sample count is the same for every tile of a grid.
  double drawn_pixels(const Tile& t) const;
  // Pixels finished past each side of the tile (inside the image), for streams
  // that encode an overlap the client crops. Same value on every renderer.
  void set_margin(int m);
  // Checkerboard frames: -1 by the budget (the default: stride 2 under 0.5
  // samples per drawn pixel, 4 under 0.3), 0 never, 2 or 4 always.
  void set_checkerboard(int mode) { checker_ = mode; }
  // The high-quality path: -1 by the budget (on from HQ_SPP samples per drawn
  // pixel, every pixel drawing; the default), 0 never, 1 always.
  void set_quality(int mode) { quality_ = mode; }
  // Tests: draw the image without the clock and words drawn over it (the
  // landmark letters still shade the terrain).
  void set_text_overlay(bool on) { text_overlay_ = on; }
  // Where a level starts empty (the first frame, or a camera that jumped), bake what the
  // whole image sees at once and the rest at about n texels a frame, so the frame is not held up by ground
  // only shadows and reflections could reach. 0 (the default): everything at once.
  void set_relief_per_frame(long long n);
  // Draw frame t into the tile's RGBA8 buffer on the device. accumulate=false draws
  // every frame independently (seeded by t only), which is what the seam test uses.
  // spp > 0 overrides the budget.
  void render(const Scene& s, const Tile& tile, double t, bool accumulate, int spp = 0);
  // Forget all history (a relaunched renderer starts like this).
  void reset_history();
  void download_rgba(std::vector<uint8_t>* out) const;  // w*h*4 bytes, row-major
  // Debug: the accumulated linear radiance (w*h*4 floats) of the last frame.
  void download_hdr(std::vector<float>* out) const;
  // Write BT.709 limited-range NV12 of dst_w x dst_h pixels whose top-left is
  // whole-image pixel (sx0, sy0) of a grid sfull_h pixels tall, area-sampled
  // from the last frame's out region (pixels beyond it repeat its edge).
  void to_nv12(void* dst, size_t pitch, int dst_w, int dst_h, int sx0, int sy0, int sfull_h);
  void sync();
  // Device NV12 buffer for an encoder input (luma rows then chroma rows).
  void* alloc_nv12(int w, int h, size_t* pitch);
  void free_dev(void* p);
  void* cu_context() const { return ctx_; }
  // Makes the renderer's device current on the calling thread (for a thread
  // that allocates or frees its buffers).
  static void bind_thread();
  // Whether frame slot k is in the history (the 8 most recent slots drawn).
  bool drew(long long k) const { return have_tile_ && ring_slot_[((k % TEMPORAL_WINDOW) + TEMPORAL_WINDOW) % TEMPORAL_WINDOW] == k; }
  // Whether the next frame at tile t continues the history drawn so far.
  bool same_tile(const Tile& t) const {
    return have_tile_ && t.w == tile_.w && t.h == tile_.h && t.full_w == tile_.full_w && t.full_h == tile_.full_h &&
           t.x0 == tile_.x0 && t.y0 == tile_.y0;
  }
  int width() const { return tile_.w; }
  int height() const { return tile_.h; }
  const RenderStats& stats() const { return stats_; }
  std::string gpu_name() const { return gpu_name_; }
  std::string pci_bus_id() const { return pci_bus_id_; }

 private:
  static constexpr int RELIEF_ROWS = 256;  // rows baked at a time
  void relief_alloc();
  void relief_bake(int level, int x0, int y0, int w, int h);
  void relief_update(const FrameParams& p);
  struct ReliefBlock { int level, x, y; };        // a square of RELIEF_BLOCK texels, by its place in the level
  std::vector<ReliefBlock> relief_cold_;          // in range and not baked yet, the next to bake last
  bool relief_was_cold_ = false;                  // the last frame was drawn with some of it missing
  long long relief_per_frame_ = 0;
  unsigned long long relief_tex_[3] = {}, relief_surf_[3] = {};
  void* relief_scratch_[2] = {};
  std::pair<int, int> relief_at_[RELIEF_LEVELS];  // each level's centre, in its texels
  void ensure_buffers(const Tile& t);
  double budget_ = 1.0e6;
  int fps_ = 30;
  Tile tile_{};
  int ex0_ = 0, ey0_ = 0, ew_ = 0, eh_ = 0, guard_ = 0;  // drawn region and reprojection reach
  int rx0_ = 0, ry0_ = 0, rw_ = 0, rh_ = 0;               // resolved region
  int ox0_ = 0, oy0_ = 0, ow_ = 0, oh_ = 0;               // out region
  int margin_ = 0;
  bool have_tile_ = false;
  void* ctx_ = nullptr;
  std::string gpu_name_, pci_bus_id_;
  // device tables
  void* noise_ = nullptr;
  void* trans_ = nullptr;
  void* sky_ = nullptr;
  // per tile (core region)
  void* rgba_ = nullptr;
  void* hdr_ = nullptr;         // final linear color (tests)
  void* display_ = nullptr;     // float4 over the resolved region: last resolved color and its weight
  void* hold_blend_ = nullptr;  // display_ as it was when the current hold began
  // per drawn region (tile plus guard band)
  void* hold_sum_ = nullptr;    // float4 rgb sum + count
  void* hold_aux_ = nullptr;    // float2 depth of the hold's first sample + the kinds of all (pack_kinds, denoise.h)
  void* ring_[TEMPORAL_WINDOW] = {};      // float4: frame's mean color + sample count
  void* ring_aux_[TEMPORAL_WINDOW] = {};  // float2: first hit distance + the kinds hit (pack_kinds, denoise.h)
  long long ring_slot_[TEMPORAL_WINDOW];  // frame slot held by each ring entry, or LLONG_MIN
  GCam ring_cam_[TEMPORAL_WINDOW];
  uint64_t hold_key_ = 0;
  int hold_n_ = 0;
  long long hold_frames_ = 0;
  int checker_ = -1;  // -1 by budget, 0 never, 2 or 4 always
  int quality_ = -1;  // -1 by budget, 0 never, 1 always
  bool text_overlay_ = true;
  double hold_budget_ = 0;  // the budget the current hold started with
  void* fill_c_ = nullptr;  // checkerboard fill output, swapped into the ring
  void* fill_a_ = nullptr;
  void* fill_g_ = nullptr;
  void* th_ = nullptr;     // float over the drawn region: the first sample's eye-ray march (k_march)
  void* ring_g_[TEMPORAL_WINDOW] = {};  // float4: frame's mean albedo guide + packed normal of the first sample and its bits (denoise.h)
  void* hold_g_ = nullptr;     // float4: hold's albedo guide sum + packed normal and its bits (denoise.h)
  void* display_g_ = nullptr;  // float4 over the resolved region: resolved albedo guide and the set of kinds its samples hit (denoise.h)
  void* hold_blend_g_ = nullptr;  // display_g_ as it was when the current hold began
  void* dn_[2] = {};           // float4 over the resolved region: the denoiser's ping-pong (E, variance)
  void* dn_gp_ = nullptr;      // float4 over the resolved region: the denoiser's guide (k_resolve)
  void* stream_ = nullptr;
  void* ev0_ = nullptr;
  void* ev1_ = nullptr;
  void* evt0_ = nullptr;  // around the trace kernel
  void* evt1_ = nullptr;
  RenderStats stats_;
};
