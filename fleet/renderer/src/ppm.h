// Frames as PPM files.
#pragma once
#include <cstdint>
#include <cstdio>
#include <string>
#include <vector>

// False when the file could not be written whole.
inline bool write_ppm(const std::string& path, int w, int h, const std::vector<uint8_t>& rgb) {
  FILE* fp = fopen(path.c_str(), "wb");
  if (!fp) return false;
  bool ok = fprintf(fp, "P6\n%d %d\n255\n", w, h) > 0 && fwrite(rgb.data(), 1, rgb.size(), fp) == rgb.size();
  return fclose(fp) == 0 && ok;
}
