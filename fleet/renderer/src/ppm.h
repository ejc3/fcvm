// Frames as PPM files.
#pragma once
#include <unistd.h>

#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <random>
#include <string>
#include <vector>

// False when the file could not be written whole.
inline bool write_ppm(const std::string& path, int w, int h, const std::vector<uint8_t>& rgb) {
  FILE* fp = fopen(path.c_str(), "wb");
  if (!fp) return false;
  bool ok = fprintf(fp, "P6\n%d %d\n255\n", w, h) > 0 && fwrite(rgb.data(), 1, rgb.size(), fp) == rgb.size();
  return fclose(fp) == 0 && ok;
}

// A name beside `path` that no other writer has, in this process, another or another VM.
inline std::string partial_name(const std::string& path) {
  std::random_device rd;
  char tail[32];
  snprintf(tail, sizeof tail, ".part-%08x%08x", rd(), rd());
  return path + tail;
}

// Whole or absent: a writer that is stopped leaves no torn file under `path`, and two that
// write the same frame at once do not share a file. False when it could not be written.
inline bool publish_ppm(const std::string& path, int w, int h, const std::vector<uint8_t>& rgb) {
  std::string partial = partial_name(path);
  if (write_ppm(partial, w, h, rgb) && rename(partial.c_str(), path.c_str()) == 0) return true;
  int e = errno;
  unlink(partial.c_str());
  errno = e;
  return false;
}
