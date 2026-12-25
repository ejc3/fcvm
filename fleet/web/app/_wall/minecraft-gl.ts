// Minecraft mode's WebGL2: one context for the whole stage. Each world is drawn into its tile's
// rectangle with viewport and scissor: the solid faces of the sections the camera sees, the faces
// with holes, the figures and their shadows, the sky behind them, and the water. A section's faces
// are a texture of eight bytes each (core/minecraft-mesh.ts), which the vertex shader reads by the
// corner's number, so a section is one plain draw: an instance a face cost a software renderer more
// than all its pixels. They wear one array of 16 x 16 pictures (core/minecraft-textures.ts). This
// file holds the shaders and the buffers.

import {
  BOX_FLOATS,
  cameraRays,
  CLOUD_NOISE,
  CLOUD_REPEAT,
  CLOUD_SPEED,
  CLOUD_SQUARE,
  CUTOUT,
  FACE_WORDS,
  FIGURE_LAYER,
  HOLED_LAYERS,
  inTheWay,
  inView,
  layer,
  LAYERS,
  TEX,
  TEX_LEVELS,
  textureLevels,
  viewProj,
  WATER_PIXELS,
  WATER_SWAYS,
  WATER_SWAY_STEPS,
  type Box,
  type McCamera,
  type McScene,
  type McSection,
  type McSky,
  type McVec3,
} from "../../core/index.ts";

/** A set of layers as the shader tests it: bit n of word n / 32. */
const layerSet = (names: readonly string[]): string => {
  const words = [0, 0, 0, 0];
  for (const n of names) words[layer(n) >> 5]! |= 1 << (layer(n) & 31);
  return `uvec4(${words.map((w) => `${w >>> 0}u`).join(", ")})`;
};
/** Pictures with no up or down to them: turned a different way on each block, so that a meadow shows no pattern. */
const TURNED = layerSet(["grass_top", "dirt", "sand", "red_sand", "gravel", "snow", "podzol_top", "path_top", "moss", "netherrack", "mud", "leaves", "birch_leaves", "spruce_leaves"]);
/** Greens that vary slowly over the land. */
const GREENS = layerSet(["grass_top", "grass_side", "leaves", "birch_leaves", "spruce_leaves", "tall_grass", "moss"]);
/** Pictures with holes: in the others alpha says how much a pixel lights itself. */
const HOLED = layerSet(HOLED_LAYERS);
/** Closed from afar. */
const LEAVES = layerSet(["leaves", "birch_leaves", "spruce_leaves"]);

/** What the sky is in a direction: the sky's own picture, and what far ground fades into. */
const AIR = `
uniform vec3 uEye, uZen, uHor, uSun, uSunCol; uniform float uNight;
vec3 airAt(vec3 d) {
  vec3 c = mix(uHor, uZen, pow(clamp(d.y, 0.0, 1.0), 0.6));
  c = mix(c, uHor * vec3(0.86, 0.9, 0.95), clamp(-d.y * 1.6, 0.0, 1.0));
  float s = max(dot(d, uSun), 0.0);
  return c + uSunCol * (0.22 * pow(s, 4.0) + 0.24 * pow(s, 40.0)) * (1.0 - 0.7 * uNight);
}`;

const LIGHT = `
${AIR}
uniform vec3 uAmb; uniform vec2 uFog; uniform vec3 uLamp[3]; uniform vec4 uRegion;
/** The light on a face: from the sky by the way it looks, from the sun where the sky is open, and from the bots' lamps at night. */
vec3 lit(vec3 n, vec3 w, float ao, float sky) {
  float turn = n.y > 0.5 ? 1.0 : n.y < -0.5 ? 0.55 : 0.72 + 0.12 * abs(n.z);
  vec3 c = uAmb * turn * (0.35 + 0.65 * sky) + uSunCol * (0.16 * turn + 0.42 * max(dot(n, uSun), 0.0)) * sky;
  c *= ao;
  if (uNight > 0.01) for (int i = 0; i < 3; i++) { vec3 d = uLamp[i] - w; c += vec3(1.0, 0.72, 0.4) * uNight * 1.5 * ao * max(dot(n, normalize(d)), 0.25) / (1.0 + 0.09 * dot(d, d)); }
  return c;
}
/** Far ground fades into the sky behind it; so does the region's edge (uRegion: its size, how wide the fade is, 0 for none): the sky's colour, and how much of it. */
vec4 haze(vec3 w) {
  vec3 to = w - uEye; float far = length(to);
  float f = smoothstep(uFog.x, uFog.y, far);
  if (uRegion.z > 0.0) { vec2 e = min(w.xz, uRegion.xy - w.xz); f = max(f, 1.0 - smoothstep(0.0, uRegion.z, min(e.x, e.y))); }
  return vec4(airAt(to / max(far, 0.001)), f);
}
vec3 hazed(vec3 c, vec3 w) { vec4 h = haze(w); return mix(c, h.rgb, h.a); }`;

/** Faces in a row of a section's texture. */
const FACE_ROW = 512;

/** A face is `unpackFace`'s layout in core/minecraft-mesh.ts. Its four corners are (u, v) = 00, 10, 01, 11, counter-clockwise from outside. */
const FACE_VS = `#version 300 es
precision highp float; precision highp int; precision highp usampler2D;
uniform mat4 uVP; uniform float uStep; uniform usampler2D uFaces;
out vec3 vWorld; out vec2 vUV; out vec2 vLit; flat out vec3 vN; flat out uint vLayer; flat out uint vFlags;
#ifdef PLAIN
out vec3 vLight; out vec4 vHaze;
${LIGHT}
#else
uniform vec3 uEye;
#endif
const float AO[4] = float[4](0.5, 0.69, 0.86, 1.0);
#ifdef WATER
const float SKY[4] = float[4](0.0, 0.33, 0.67, 1.0);
#else
const float SKY[4] = float[4](0.42, 0.62, 0.82, 1.0);
#endif
void main() {
  int n = gl_VertexID >> 2;
  uvec2 face = texelFetch(uFaces, ivec2(n % ${FACE_ROW}, n / ${FACE_ROW}), 0).rg;
  uint a = face.x, b = face.y;
  float wide = (a >> 31u) != 0u ? 1.0 : uStep;
  vec3 at = vec3(float(a & 1023u), float((a >> 20u) & 255u), float((a >> 10u) & 1023u));
  uint dir = (a >> 28u) & 7u;
  float run = float(((b >> 23u) & 31u) + 1u);
  uint ao = (b >> 7u) & 255u, sky = (b >> 15u) & 255u;
  // the quad is cut along the diagonal that joins its lighter corners
  uint k = uint(gl_VertexID & 3);
  if ((ao & 3u) + (ao >> 6u) > ((ao >> 2u) & 3u) + ((ao >> 4u) & 3u)) k = uvec4(1u, 3u, 0u, 2u)[k];
  float u = float(k & 1u), v = float(k >> 1u);
  vec3 p = at; vec2 uv;
  if (dir == 0u) { p += vec3(u * run * wide, 0.0, (1.0 - v) * wide); vN = vec3(0.0, 1.0, 0.0); uv = p.xz; }
  else if (dir == 1u) { p += vec3(u * wide, 0.0, v * wide); vN = vec3(0.0, -1.0, 0.0); uv = p.xz; }
  else {
    p.y -= (1.0 - v) * run;
    if (dir == 2u) { p.x += wide; p.z += (1.0 - u) * wide; vN = vec3(1.0, 0.0, 0.0); uv = vec2(-p.z, -p.y); }
    else if (dir == 3u) { p.z += u * wide; vN = vec3(-1.0, 0.0, 0.0); uv = vec2(p.z, -p.y); }
    else if (dir == 4u) { p.z += wide; p.x += u * wide; vN = vec3(0.0, 0.0, 1.0); uv = vec2(p.x, -p.y); }
    else if (dir == 5u) { p.x += (1.0 - u) * wide; vN = vec3(0.0, 0.0, -1.0); uv = vec2(-p.x, -p.y); }
    else if (ao != ${CUTOUT.diagonal}u) {
      // a panel through the middle of its block, whole, one half of it or its post alone, turns its front to the eye
      vec2 to = uEye.xz - p.xz - 0.5;
      if (dir == 6u ? to.y < 0.0 : to.x > 0.0) u = 1.0 - u;
      float w = ao == ${CUTOUT.high}u ? 0.5 + 0.5 * u : ao == ${CUTOUT.low}u ? 0.5 * u : ao == ${CUTOUT.post}u ? 0.375 + 0.25 * u : u;
      if (dir == 6u) { p.xz += vec2(w, 0.5); vN = vec3(0.0, 0.0, to.y < 0.0 ? -1.0 : 1.0); }
      else { p.xz += vec2(0.5, w); vN = vec3(to.x < 0.0 ? -1.0 : 1.0, 0.0, 0.0); }
      uv = vec2(w, -p.y); }
    else {
      // a cut-out turns its front to the eye
      vec2 to = uEye.xz - p.xz - 0.5;
      if ((dir == 6u ? to.y - to.x : to.x + to.y) < 0.0) u = 1.0 - u;
      p.xz += dir == 6u ? vec2(0.1 + 0.8 * u) : vec2(0.1 + 0.8 * u, 0.9 - 0.8 * u); vN = vec3(0.0, 1.0, 0.0); uv = vec2(u, -p.y); }
  }
  vLit = vec2(AO[(ao >> (k * 2u)) & 3u], SKY[(sky >> (k * 2u)) & 3u]);
  if (dir > 5u) vLit.x = 1.0;
  vLayer = b & 127u; vFlags = b >> 28u; vUV = uv;
#ifdef WATER
  if (vN.y > 0.5 || v > 0.5) p.y -= 0.12;
#endif
  vWorld = p;
#ifdef PLAIN
  vLight = lit(vN, p, vLit.x, vLit.y); vHaze = haze(p);
#endif
  gl_Position = uVP * vec4(p, 1.0);
}`;

/**
 * The faces, lit. PLAIN is what a device that draws with less detail gets (FRAME_LEVELS): the same
 * pictures, with light and haze worked out at a face's corners and not at each pixel.
 */
const FACE_FS = `#version 300 es
precision highp float; precision highp int; precision mediump sampler2DArray;
in vec3 vWorld; in vec2 vUV; in vec2 vLit; flat in vec3 vN; flat in uint vLayer; flat in uint vFlags;
uniform sampler2DArray uTex;
#ifdef HOLES
uniform vec3 uSubject; uniform float uCut; uniform bool uOpen;
#endif
out vec4 o;
#ifdef PLAIN
in vec3 vLight; in vec4 vHaze; uniform vec3 uEye;
#else
${LIGHT}
#endif
float hash(vec3 p) { p = fract(p * vec3(0.1031, 0.1030, 0.0973)); p += dot(p, p.yzx + 33.33); return fract((p.x + p.y) * p.z); }
bool among(uvec4 set) { return ((set[vLayer >> 5u] >> (vLayer & 31u)) & 1u) == 1u; }
void main() {
#if defined(HOLES) || !defined(PLAIN)
  vec3 block = floor(vWorld - vN * 0.25);
#endif
#ifdef HOLES
  // Whole blocks of a tree between the camera and what it looks at are left out; those of a build
  // only where one hides that (uOpen). What the subject stands on stays.
  if (uCut > 0.0 && (vFlags & (uOpen ? 9u : 8u)) != 0u && block.y + 1.5 > uSubject.y) {
    vec3 c = block + 0.5 - uEye, l = uSubject - uEye;
    float t = clamp(dot(c, l) / dot(l, l), 0.0, 1.0);
    // and all of a build that is over that line, so that no part of it is left in the air
    if ((vFlags & 1u) != 0u) { t = clamp(dot(c.xz, l.xz) / max(dot(l.xz, l.xz), 0.01), 0.0, 1.0); c.y = min(c.y, l.y * t); }
    if (distance(c, l * t) < uCut * (0.75 + 0.6 * t) || dot(c, c) < 16.0) discard;
  }
#endif
#ifdef PLAIN
  vec4 tex = texture(uTex, vec3(vUV, float(vLayer)));
  bool closed = true;
#else
  vec2 dx = dFdx(vUV), dy = dFdy(vUV), uv = vUV;
  bool closed = max(length(dx), length(dy)) >= 0.04;
  float near = clamp(1.6 - max(length(dx), length(dy)) * 6.0, 0.0, 1.0);
  float h = hash(block + 7.0);
  if (among(${TURNED})) {
    vec2 g = fract(uv);
    if (h > 0.5) { g = g.yx; dx = dx.yx; dy = dy.yx; }
    if (fract(h * 8.0) > 0.5) { g.x = 1.0 - g.x; dx.x = -dx.x; dy.x = -dy.x; }
    if (fract(h * 16.0) > 0.5) { g.y = 1.0 - g.y; dx.y = -dx.y; dy.y = -dy.y; }
    uv = g;
  }
  vec4 tex = textureGrad(uTex, vec3(uv, float(vLayer)), dx, dy);
#endif
#ifdef HOLES
  // far leaves are closed, dark where their holes are: sky through a wood's many small holes would glitter
  if (tex.a < 0.5 && among(${HOLED})) { if (!among(${LEAVES}) || !closed) discard; tex.rgb *= 0.55; }
  float own = among(${HOLED}) ? 0.0 : 1.0 - tex.a;
#else
  float own = 1.0 - tex.a;
#endif
#ifdef PLAIN
  vec3 alb = tex.rgb, light = vLight;
#else
  vec3 alb = tex.rgb * (1.0 + (h - 0.5) * 0.09 * near);
  if (among(${GREENS})) {
    float s = sin(vWorld.x * 0.071 + 1.3) + sin(vWorld.z * 0.083 + vWorld.x * 0.031) + sin(vWorld.z * 0.047 - 0.7);
    alb *= mix(vec3(0.9, 0.97, 0.92), vec3(1.1, 1.03, 0.94), s / 6.0 + 0.5);
  }
  vec3 light = lit(vN, vWorld, vLit.x, vLit.y);
#endif
  vec3 c = mix(alb * light, alb * 1.2, own);
  // a column that changed a moment ago glows
  if ((vFlags & 2u) != 0u) c = mix(c, alb * 1.15 + 0.22, 0.6);
  // one that differs from the fork's source is outlined
  if ((vFlags & 4u) != 0u) {
    vec2 g = fract(vUV); float e = min(min(g.x, 1.0 - g.x), min(g.y, 1.0 - g.y));
    c = mix(c, vec3(1.0, 0.93, 0.55), (1.0 - smoothstep(0.06, 0.16, e)) * 0.95 + 0.12);
  }
#ifdef PLAIN
  o = vec4(mix(c, vHaze.rgb, vHaze.a), 1.0);
#else
  o = vec4(hazed(c, vWorld), 1.0);
#endif
}`;

const WATER_FS = `#version 300 es
precision highp float; precision highp int; precision mediump sampler2DArray;
in vec3 vWorld; in vec2 vUV; in vec2 vLit; flat in vec3 vN; flat in uint vLayer; flat in uint vFlags;
uniform sampler2DArray uTex; uniform float uTime;
out vec4 o;
${LIGHT}
void main() {
  // the surface moves a texture's pixel at a time, two copies over each other
  float t = floor(uTime * ${WATER_PIXELS}.0) / ${TEX}.0;
  vec3 a = texture(uTex, vec3(vUV + vec2(t * 0.5, sin(floor(uTime * ${WATER_SWAYS}.0) * ${(2 * Math.PI) / WATER_SWAY_STEPS}) * 0.12), float(vLayer))).rgb;
  vec3 b = texture(uTex, vec3(vUV.yx * 0.5 + vec2(-t * 0.25, t * 0.25), float(vLayer))).rgb;
  vec3 alb = (a + b) * 0.5;
  alb += smoothstep(0.02, 0.12, a.g * b.g - 0.2) * 0.16;
  float deep = vN.y > 0.5 ? vLit.y : 0.5;
  alb = mix(alb * vec3(1.05, 1.2, 1.05), alb * vec3(0.62, 0.74, 0.86), deep);
  vec3 v = normalize(uEye - vWorld);
  float fr = vN.y > 0.5 ? pow(1.0 - clamp(v.y, 0.0, 1.0), 4.0) : 0.0;
  vec3 c = alb * lit(vN, vWorld, 1.0, 1.0);
  c = mix(c, airAt(reflect(-v, vN)), 0.08 + 0.5 * fr);
  if (vN.y > 0.5) c += uSunCol * pow(max(dot(reflect(-v, vN), uSun), 0.0), 60.0) * 0.5 * step(0.5, fract(a.b * 9.0));
  o = vec4(hazed(c, vWorld), mix(0.62, 0.86, max(deep, fr)));
}`;

const BOX_VS = `#version 300 es
precision highp float; precision highp int;
layout(location=0) in vec3 aPos; layout(location=1) in vec3 aN;
layout(location=2) in vec3 iPos; layout(location=3) in vec3 iSize; layout(location=4) in vec2 iTurn; layout(location=5) in vec3 iCol; layout(location=6) in vec2 iKind;
uniform mat4 uVP;
out vec3 vWorld; out vec3 vN; out vec3 vCol; out vec2 vUV; out vec2 vAt; flat out float vGlow; flat out float vLayer;
void main() {
  vec3 l = (aPos - vec3(0.5, 1.0, 0.5)) * iSize, n = aN;
  // a limb swings about its top
  float cs = cos(iTurn.y), sn = sin(iTurn.y);
  l = vec3(l.x, l.y * cs - l.z * sn + iSize.y, l.y * sn + l.z * cs); n = vec3(n.x, n.y * cs - n.z * sn, n.y * sn + n.z * cs);
  float c = cos(iTurn.x), s = sin(iTurn.x);
  vWorld = iPos + vec3(l.x * c - l.z * s, l.y, l.x * s + l.z * c);
  vN = vec3(n.x * c - n.z * s, n.y, n.x * s + n.z * c);
  // a part's three pictures: its front, its sides, its top; the back of a head is hair, as its top is
  float face = aN.z > 0.5 ? 0.0 : abs(aN.y) > 0.5 || (aN.z < -0.5 && iKind.y == 1.0) ? 2.0 : 1.0;
  vLayer = ${FIGURE_LAYER}.0 + iKind.y * 3.0 + face;
  vUV = abs(aN.y) > 0.5 ? aPos.xz : vec2(abs(aN.x) > 0.5 ? aPos.z : aPos.x, 1.0 - aPos.y);
  vCol = iCol; vGlow = iKind.x; vAt = aPos.xz * 2.0 - 1.0;
  gl_Position = uVP * vec4(vWorld, 1.0);
}`;

const BOX_FS = `#version 300 es
precision highp float; precision highp int; precision mediump sampler2DArray;
in vec3 vWorld; in vec3 vN; in vec3 vCol; in vec2 vUV; in vec2 vAt; flat in float vGlow; flat in float vLayer;
uniform sampler2DArray uTex;
out vec4 o;
${LIGHT}
void main() {
  // below 0: the soft shadow a figure stands on
  if (vGlow < 0.0) { o = vec4(0.0, 0.0, 0.0, 0.42 * (1.0 - smoothstep(0.35, 1.0, length(vAt)))); return; }
  vec4 tex = texture(uTex, vec3(vUV, vLayer));
  vec3 alb = mix(tex.rgb * vCol, tex.rgb, tex.a);
  vec3 c = mix(alb * lit(normalize(vN), vWorld, 1.0, 1.0), alb * 1.2, vGlow);
  // a light is not lost in the haze
  o = vec4(vGlow > 0.9 ? c : hazed(c, vWorld), 1.0);
}`;

const SKY_VS = `#version 300 es
precision highp float;
uniform vec3 uRight, uUp, uForward; out vec3 vDir;
void main() {
  vec2 p = vec2(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0);
  vDir = uForward + uRight * p.x + uUp * p.y; gl_Position = vec4(p, 1.0, 1.0);
}`;

const SKY_FS = `#version 300 es
precision highp float; precision highp int;
in vec3 vDir; uniform float uTime, uCloud, uSunUp; out vec4 o;
${AIR}
float hash(vec2 p) { vec3 q = fract(vec3(p.xyx) * 0.1031); q += dot(q, q.yzx + 33.33); return fract((q.x + q.y) * q.z); }
/** Whether cloud fills a square of the cloud layer: slow noise, cut hard. */
float cloud(vec2 c) {
  c.x = mod(c.x, ${CLOUD_REPEAT * CLOUD_NOISE}.0);
  vec2 i = floor(c / ${CLOUD_NOISE}.0), f = fract(c / ${CLOUD_NOISE}.0); f = f * f * (3.0 - 2.0 * f);
  float r = mod(i.x + 1.0, ${CLOUD_REPEAT}.0);
  float n = mix(mix(hash(i), hash(vec2(r, i.y)), f.x), mix(hash(i + vec2(0.0, 1.0)), hash(vec2(r, i.y + 1.0)), f.x), f.y);
  return step(0.62, n * 0.8 + hash(c) * 0.24);
}
void main() {
  vec3 d = normalize(vDir), c = airAt(d);
  // the sun, or the moon, is a square
  vec3 sx = normalize(cross(vec3(0.0, 0.0, 1.0), uSun)), sy = cross(uSun, sx);
  float along = dot(d, uSun);
  if (along > 0.0) {
    vec2 q = vec2(dot(d, sx), dot(d, sy)) / along;
    float r = max(abs(q.x), abs(q.y));
    if (uSunUp > 0.5) { if (r < 0.13) c = mix(c, uSunCol, 0.35); if (r < 0.085) c = mix(vec3(1.0, 0.97, 0.82), uSunCol, 0.2) * 1.05; }
    else if (r < 0.06) { vec2 m = floor(q / 0.015); c = vec3(0.86, 0.89, 0.95) * (hash(m + 40.0) > 0.72 ? 0.78 : 1.0); }
  }
  if (uNight > 0.02 && d.y > 0.0) {
    vec3 a = abs(d); vec2 face = a.y > max(a.x, a.z) ? d.xz / a.y : a.x > a.z ? d.yz / a.x + 5.0 : d.xy / a.z + 11.0;
    vec2 cell = floor(face * 90.0);
    if (hash(cell) > 0.992) c += vec3(0.8) * uNight * (0.4 + 0.6 * hash(cell + 9.0)) * smoothstep(0.0, 0.25, d.y);
  }
  if (d.y > 0.015) {
    float t = uCloud / d.y; vec2 p = uEye.xz + d.xz * t + vec2(uTime * ${CLOUD_SPEED}, 0.0);
    float k = cloud(floor(p / ${CLOUD_SQUARE}.0)) * (1.0 - smoothstep(350.0, 1100.0, t));
    c = mix(c, mix(vec3(1.0), uHor, 0.25) * (0.25 + 0.75 * clamp(dot(uSunCol, vec3(0.4)) + 0.05, 0.0, 1.0)) , k * 0.78);
  }
  o = vec4(c, 1.0);
}`;

/** How long the page waits for the GPU to finish a frame before it draws the next anyway. */
const FENCE_WAIT_MS = 5000;

interface Program {
  p: WebGLProgram;
  u: Record<string, WebGLUniformLocation | null>;
}

function program(gl: WebGL2RenderingContext, vs: string, fs: string): Program {
  const p = gl.createProgram();
  for (const [type, src] of [
    [gl.VERTEX_SHADER, vs],
    [gl.FRAGMENT_SHADER, fs],
  ] as const) {
    const s = gl.createShader(type)!;
    gl.shaderSource(s, src);
    gl.compileShader(s);
    if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error(`shader: ${gl.getShaderInfoLog(s) ?? ""}`);
    gl.attachShader(p, s);
    gl.deleteShader(s);
  }
  gl.linkProgram(p);
  if (!gl.getProgramParameter(p, gl.LINK_STATUS)) throw new Error(`program: ${gl.getProgramInfoLog(p) ?? ""}`);
  const u: Program["u"] = {};
  const count = gl.getProgramParameter(p, gl.ACTIVE_UNIFORMS) as number;
  for (let i = 0; i < count; i++) {
    const name = gl.getActiveUniform(p, i)!.name.replace("[0]", "");
    u[name] = gl.getUniformLocation(p, name);
  }
  return { p, u };
}

/** A section's faces on the GPU. */
interface GpuSection {
  section: McSection;
  tex: WebGLTexture;
}

interface GpuWorld {
  scene: McScene;
  sections: GpuSection[];
}

export interface WorldDraw {
  id: string;
  /** CSS pixels from the canvas's top left corner. */
  rect: Box;
  scene: McScene;
  cam: McCamera;
  sky: McSky;
  /** Box instances drawn this frame only: the figures, and the shadows they stand on. */
  figures: Float32Array;
  shadows: Float32Array;
  /** Up to three lights the bots carry at night. */
  lamps: readonly McVec3[];
  /** Seconds the clouds and the water have moved for: the same number again for a view that stands still. */
  time: number;
  /** Light worked out at the faces' corners, not at each pixel: with less than full detail. */
  plain: boolean;
}

export class McGl {
  /** The context was lost: nothing is drawn any more. */
  lost = false;
  /** The browser draws WebGL on the CPU (SwiftShader, llvmpipe): expect long frames. */
  readonly software: boolean;
  /** Draw calls of the last frame. */
  calls = 0;
  private readonly canvas: HTMLCanvasElement;
  private readonly gl: WebGL2RenderingContext;
  private readonly solid: Program;
  private readonly holes: Program;
  private readonly plainSolid: Program;
  private readonly plainHoles: Program;
  private readonly water: Program;
  private readonly box: Program;
  private readonly sky: Program;
  private readonly cubeGeo: WebGLBuffer;
  private readonly textures: WebGLTexture;
  /** Two triangles a face, for the largest section so far: the corners' numbers are all a face's vertices have. */
  private readonly faceVao: WebGLVertexArrayObject;
  private readonly corners: WebGLBuffer;
  private cornerFaces = 0;
  private readonly skyVao: WebGLVertexArrayObject;
  private readonly figVao: WebGLVertexArrayObject;
  private readonly figBuf: WebGLBuffer;
  private readonly worlds = new Map<string, GpuWorld>();
  private scale = 1;
  /** Signals when the GPU has finished the last frame. */
  private fence: WebGLSync | null = null;
  private fencedAt = 0;
  /** Frames whose fence never signalled within FENCE_WAIT_MS: drawn past, and counted. */
  stalls = 0;
  private readonly onLost: (e: Event) => void;

  /** Null when the browser gives no WebGL2 context or cannot build the shaders. */
  static create(canvas: HTMLCanvasElement, preserve: boolean, lost: () => void): McGl | null {
    const gl = canvas.getContext("webgl2", { antialias: true, alpha: false, preserveDrawingBuffer: preserve, powerPreference: "low-power" });
    if (!gl) return null;
    try {
      return new McGl(canvas, gl, lost);
    } catch (e) {
      // the page goes on with the flat map: this says what the browser had against the shaders
      console.error("Minecraft 3D view:", e instanceof Error ? e.message : e);
      return null;
    }
  }

  private constructor(canvas: HTMLCanvasElement, gl: WebGL2RenderingContext, lost: () => void) {
    this.canvas = canvas;
    this.gl = gl;
    const info = gl.getExtension("WEBGL_debug_renderer_info");
    this.software = /swiftshader|llvmpipe|software/i.test(String(info ? gl.getParameter(info.UNMASKED_RENDERER_WEBGL) : ""));
    const defined = (name: string, src: string) => src.replace("\n", `\n#define ${name}\n`);
    this.solid = program(gl, FACE_VS, FACE_FS);
    this.holes = program(gl, FACE_VS, defined("HOLES", FACE_FS));
    this.plainSolid = program(gl, defined("PLAIN", FACE_VS), defined("PLAIN", FACE_FS));
    this.plainHoles = program(gl, defined("PLAIN", FACE_VS), defined("PLAIN", defined("HOLES", FACE_FS)));
    this.water = program(gl, defined("WATER", FACE_VS), WATER_FS);
    this.box = program(gl, BOX_VS, BOX_FS);
    this.sky = program(gl, SKY_VS, SKY_FS);
    const quad = (a: number[], b: number[], c: number[], d: number[], n: number[]) => [a, b, c, a, c, d].flatMap((v) => [...v, ...n]);
    const cube = [
      ...quad([0, 1, 0], [0, 1, 1], [1, 1, 1], [1, 1, 0], [0, 1, 0]),
      ...quad([0, 0, 0], [0, 0, 1], [0, 1, 1], [0, 1, 0], [-1, 0, 0]),
      ...quad([1, 0, 0], [1, 1, 0], [1, 1, 1], [1, 0, 1], [1, 0, 0]),
      ...quad([0, 0, 0], [0, 1, 0], [1, 1, 0], [1, 0, 0], [0, 0, -1]),
      ...quad([0, 0, 1], [1, 0, 1], [1, 1, 1], [0, 1, 1], [0, 0, 1]),
    ];
    this.cubeGeo = this.buffer(new Float32Array(cube));
    this.textures = gl.createTexture();
    gl.bindTexture(gl.TEXTURE_2D_ARRAY, this.textures);
    gl.texStorage3D(gl.TEXTURE_2D_ARRAY, TEX_LEVELS, gl.RGBA8, TEX, TEX, LAYERS.length);
    textureLevels().forEach((px, k) => gl.texSubImage3D(gl.TEXTURE_2D_ARRAY, k, 0, 0, 0, TEX >> k, TEX >> k, LAYERS.length, gl.RGBA, gl.UNSIGNED_BYTE, px));
    // square pixels up close, the smaller copies far away
    gl.texParameteri(gl.TEXTURE_2D_ARRAY, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
    gl.texParameteri(gl.TEXTURE_2D_ARRAY, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);
    const sharp = this.software ? null : gl.getExtension("EXT_texture_filter_anisotropic");
    if (sharp) gl.texParameterf(gl.TEXTURE_2D_ARRAY, sharp.TEXTURE_MAX_ANISOTROPY_EXT, Math.min(4, gl.getParameter(sharp.MAX_TEXTURE_MAX_ANISOTROPY_EXT) as number));
    this.faceVao = gl.createVertexArray();
    this.corners = gl.createBuffer();
    gl.bindVertexArray(this.faceVao);
    gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, this.corners);
    this.skyVao = gl.createVertexArray();
    this.figBuf = gl.createBuffer();
    this.figVao = this.boxVao(this.figBuf);
    gl.bindVertexArray(null);
    this.onLost = (e) => {
      e.preventDefault();
      this.lost = true;
      this.worlds.clear();
      this.fence = null;
      lost();
    };
    canvas.addEventListener("webglcontextlost", this.onLost);
  }

  private buffer(data: Float32Array): WebGLBuffer {
    const gl = this.gl;
    const b = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, b);
    gl.bufferData(gl.ARRAY_BUFFER, data, gl.STATIC_DRAW);
    return b;
  }

  /** A vertex array that draws the unit cube once per instance of `instances`. */
  private boxVao(instances: WebGLBuffer): WebGLVertexArrayObject {
    const gl = this.gl;
    const vao = gl.createVertexArray();
    gl.bindVertexArray(vao);
    gl.bindBuffer(gl.ARRAY_BUFFER, this.cubeGeo);
    gl.enableVertexAttribArray(0);
    gl.vertexAttribPointer(0, 3, gl.FLOAT, false, 24, 0);
    gl.enableVertexAttribArray(1);
    gl.vertexAttribPointer(1, 3, gl.FLOAT, false, 24, 12);
    gl.bindBuffer(gl.ARRAY_BUFFER, instances);
    for (const [loc, size, off] of [
      [2, 3, 0],
      [3, 3, 12],
      [4, 2, 24],
      [5, 3, 32],
      [6, 2, 44],
    ] as const) {
      gl.enableVertexAttribArray(loc);
      gl.vertexAttribPointer(loc, size, gl.FLOAT, false, BOX_FLOATS * 4, off);
      gl.vertexAttribDivisor(loc, 1);
    }
    return vao;
  }

  /** How many worlds hold buffers on the GPU. */
  get held(): number {
    return this.worlds.size;
  }

  /** Size the canvas for a stage of `w` x `h` CSS pixels at `scale` device pixels each. */
  resize(w: number, h: number, scale: number): void {
    const W = Math.max(1, Math.round(w * scale));
    const H = Math.max(1, Math.round(h * scale));
    if (this.canvas.width !== W || this.canvas.height !== H) {
      this.canvas.width = W;
      this.canvas.height = H;
    }
    this.scale = scale;
  }

  /** Start a frame: the whole canvas is the page's background. */
  begin(): void {
    const gl = this.gl;
    this.calls = 0;
    gl.disable(gl.SCISSOR_TEST);
    gl.clearColor(6 / 255, 8 / 255, 11 / 255, 1);
    gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
  }

  /** End a frame: leave a marker the GPU reaches when it has drawn it. */
  end(now: number): void {
    const gl = this.gl;
    if (this.fence) gl.deleteSync(this.fence);
    this.fence = gl.fenceSync(gl.SYNC_GPU_COMMANDS_COMPLETE, 0);
    this.fencedAt = now;
    gl.flush();
  }

  /**
   * Whether the GPU is still drawing the last frame. The page draws no new frame until it is done:
   * a renderer slower than the page would otherwise fall ever further behind, and the time a frame
   * really took is what the frame guard needs.
   */
  busy(now: number): boolean {
    if (this.fence === null || this.lost) return false;
    const gl = this.gl;
    const r = gl.clientWaitSync(this.fence, 0, 0);
    if (r === gl.TIMEOUT_EXPIRED) {
      if (now - this.fencedAt < FENCE_WAIT_MS) return true;
      // A fence that never signals must not freeze the view: draw past it, and count it.
      this.stalls++;
    }
    gl.deleteSync(this.fence);
    this.fence = null;
    return false;
  }

  /** Corner numbers for a section of `n` faces: 0 1 2 and 1 3 2 of each face's four. */
  private fitCorners(n: number): void {
    if (n <= this.cornerFaces) return;
    const gl = this.gl;
    this.cornerFaces = Math.max(4096, 2 ** Math.ceil(Math.log2(n)));
    const list = new Uint32Array(this.cornerFaces * 6);
    for (let i = 0; i < this.cornerFaces; i++) for (let k = 0; k < 6; k++) list[i * 6 + k] = i * 4 + [0, 1, 2, 1, 3, 2][k]!;
    gl.bindVertexArray(this.faceVao);
    gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, list, gl.STATIC_DRAW);
    gl.bindVertexArray(null);
  }

  /** Put a world's sections on the GPU: only those that changed since the last time. */
  private upload(id: string, scene: McScene): GpuWorld {
    const gl = this.gl;
    const old = this.worlds.get(id);
    if (old?.scene === scene) return old;
    const have = new Map(old?.sections.map((s) => [s.section, s]));
    const kept = scene.sections.map((section) => {
      const s = have.get(section);
      have.delete(section);
      return s ?? null;
    });
    // a changed section takes over the texture of one that is gone
    const free = [...have.values()];
    const sections = scene.sections.map((section, k): GpuSection => {
      const same = kept[k];
      if (same) return same;
      const tex = free.pop()?.tex ?? gl.createTexture();
      const n = section.faces.length / FACE_WORDS;
      const rows = Math.max(1, Math.ceil(n / FACE_ROW));
      const data = new Uint32Array(rows * FACE_ROW * FACE_WORDS);
      data.set(section.faces);
      gl.bindTexture(gl.TEXTURE_2D, tex);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RG32UI, FACE_ROW, rows, 0, gl.RG_INTEGER, gl.UNSIGNED_INT, data);
      this.fitCorners(n);
      return { section, tex };
    });
    for (const s of free) gl.deleteTexture(s.tex);
    const w = { scene, sections };
    this.worlds.set(id, w);
    return w;
  }

  /** Draw one world into its rectangle. */
  world(d: WorldDraw): void {
    if (this.lost) return;
    const gl = this.gl;
    const g = this.upload(d.id, d.scene);
    const x = Math.round(d.rect.x * this.scale);
    const w = Math.round(d.rect.w * this.scale);
    const h = Math.round(d.rect.h * this.scale);
    const y = this.canvas.height - Math.round(d.rect.y * this.scale) - h;
    if (w <= 0 || h <= 0) return;
    gl.viewport(x, y, w, h);
    gl.enable(gl.SCISSOR_TEST);
    gl.scissor(x, y, w, h);
    const { cam, sky } = d;
    const vp = viewProj(cam, w / h);
    const lamps = new Float32Array(9);
    d.lamps.slice(0, 3).forEach((l, i) => lamps.set(l, i * 3));
    const air = (p: Program) => {
      gl.useProgram(p.p);
      gl.uniform3fv(p.u["uEye"]!, cam.eye);
      gl.uniform3fv(p.u["uSun"]!, sky.light);
      gl.uniform3fv(p.u["uSunCol"]!, sky.lightColor);
      gl.uniform3fv(p.u["uZen"]!, sky.zenith);
      gl.uniform3fv(p.u["uHor"]!, sky.horizon);
      gl.uniform1f(p.u["uNight"]!, sky.night);
    };
    const lit = (p: Program) => {
      air(p);
      gl.uniformMatrix4fv(p.u["uVP"]!, false, vp);
      gl.uniform3fv(p.u["uAmb"]!, sky.ambient);
      gl.uniform2f(p.u["uFog"]!, cam.fog[0], cam.fog[1]);
      gl.uniform4f(p.u["uRegion"]!, d.scene.w, d.scene.h, cam.edgeFade, 0);
      gl.uniform3fv(p.u["uLamp"]!, lamps);
      gl.uniform1i(p.u["uTex"]!, 1);
    };
    gl.activeTexture(gl.TEXTURE1);
    gl.bindTexture(gl.TEXTURE_2D_ARRAY, this.textures);
    gl.activeTexture(gl.TEXTURE0);

    // The sections the camera sees, the nearest first: what they hide is then not shaded.
    const away = (s: McSection) => Math.hypot((s.min[0] + s.max[0]) / 2 - cam.eye[0], (s.min[2] + s.max[2]) / 2 - cam.eye[2]);
    const seen = g.sections.filter((s) => s.section.faces.length > 0 && inView(vp, s.section.min, s.section.max)).sort((a, b) => away(a.section) - away(b.section));
    const faces = (p: Program, first: (s: McSection) => number, count: (s: McSection) => number, among = seen) => {
      gl.uniform1f(p.u["uStep"]!, d.scene.step);
      gl.uniform1i(p.u["uFaces"]!, 0);
      gl.bindVertexArray(this.faceVao);
      for (const s of among) {
        const n = count(s.section);
        if (n === 0) continue;
        gl.bindTexture(gl.TEXTURE_2D, s.tex);
        gl.drawElements(gl.TRIANGLES, n * 6, gl.UNSIGNED_INT, first(s.section) * 24);
        this.calls++;
      }
    };

    gl.enable(gl.DEPTH_TEST);
    gl.depthFunc(gl.LEQUAL);
    gl.clear(gl.DEPTH_BUFFER_BIT);
    gl.disable(gl.BLEND);
    gl.enable(gl.CULL_FACE);
    const solid = d.plain ? this.plainSolid : this.solid;
    const holes = d.plain ? this.plainHoles : this.holes;
    const cut = (p: Program) => {
      gl.uniform3fv(p.u["uSubject"]!, cam.subject);
      gl.uniform1f(p.u["uCut"]!, cam.cut);
      gl.uniform1i(p.u["uOpen"]!, cam.open ? 1 : 0);
    };
    const [cutOpen, whole] = [true, false].map((open) => seen.filter((s) => (cam.open && inTheWay(cam, s.section)) === open)) as [typeof seen, typeof seen];
    if (cutOpen.length > 0) {
      // a build is in the way: it is drawn cut open, and the back of its far walls shows
      gl.disable(gl.CULL_FACE);
      lit(holes);
      cut(holes);
      faces(holes, () => 0, (s) => s.solid, cutOpen);
      gl.enable(gl.CULL_FACE);
    }
    lit(solid);
    faces(solid, () => 0, (s) => s.solid, whole);

    lit(this.box);
    gl.bindVertexArray(this.figVao);
    gl.bindBuffer(gl.ARRAY_BUFFER, this.figBuf);
    gl.bufferData(gl.ARRAY_BUFFER, d.figures, gl.DYNAMIC_DRAW);
    gl.drawArraysInstanced(gl.TRIANGLES, 0, 30, d.figures.length / BOX_FLOATS);

    // through the holes in a near tree's leaves its far side shows; with less detail they have none
    if (!d.plain) gl.disable(gl.CULL_FACE);
    lit(holes);
    cut(holes);
    faces(holes, (s) => s.solid, (s) => s.cut);
    gl.disable(gl.CULL_FACE);

    air(this.sky);
    const rays = cameraRays(cam, w / h);
    gl.uniform3fv(this.sky.u["uRight"]!, rays.right);
    gl.uniform3fv(this.sky.u["uUp"]!, rays.up);
    gl.uniform3fv(this.sky.u["uForward"]!, rays.forward);
    gl.uniform1f(this.sky.u["uSunUp"]!, sky.sunUp ? 1 : 0);
    gl.uniform1f(this.sky.u["uTime"]!, d.time);
    // the clouds are over the land, and never at the eye's own height
    gl.uniform1f(this.sky.u["uCloud"]!, Math.max(40, d.scene.floor + 110 - cam.eye[1]));
    gl.bindVertexArray(this.skyVao);
    gl.drawArrays(gl.TRIANGLES, 0, 3);

    gl.enable(gl.BLEND);
    gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
    gl.depthMask(false);
    gl.useProgram(this.box.p);
    gl.bindVertexArray(this.figVao);
    gl.bindBuffer(gl.ARRAY_BUFFER, this.figBuf);
    gl.bufferData(gl.ARRAY_BUFFER, d.shadows, gl.DYNAMIC_DRAW);
    gl.drawArraysInstanced(gl.TRIANGLES, 0, 6, d.shadows.length / BOX_FLOATS);
    lit(this.water);
    gl.uniform1f(this.water.u["uTime"]!, d.time);
    faces(this.water, (s) => s.solid + s.cut, (s) => s.water);
    gl.depthMask(true);
    gl.disable(gl.BLEND);
    gl.bindVertexArray(null);
    this.calls += 3;
  }

  /** Give back one world's buffers (its tile left the screen or lost its world). */
  release(id: string): void {
    for (const s of this.worlds.get(id)?.sections ?? []) this.gl.deleteTexture(s.tex);
    this.worlds.delete(id);
  }

  /** Give back every world's buffers (the tab is hidden); they are uploaded again when drawn. */
  releaseAll(): void {
    for (const id of [...this.worlds.keys()]) this.release(id);
  }

  dispose(): void {
    this.canvas.removeEventListener("webglcontextlost", this.onLost);
    this.releaseAll();
    const gl = this.gl;
    if (this.fence) gl.deleteSync(this.fence);
    this.fence = null;
    for (const p of [this.solid, this.holes, this.plainSolid, this.plainHoles, this.water, this.box, this.sky]) gl.deleteProgram(p.p);
    for (const b of [this.cubeGeo, this.figBuf, this.corners]) gl.deleteBuffer(b);
    for (const v of [this.faceVao, this.skyVao, this.figVao]) gl.deleteVertexArray(v);
    gl.deleteTexture(this.textures);
    this.lost = true;
  }
}
