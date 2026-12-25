// Instanced WebGL2 Solari split-flap board renderer (1,000 cards in 1 draw call, or 6x6 macro cards
// in Remember mode) with automatic Canvas2D fallback. Draws folding flaps with a hairline center
// seam, luminance-scaled hinge pins, Retina IBM Plex Mono 700 glyph atlas, and WCAG contrast ink.

import {
  BOARD_COLS,
  BOARD_ROWS,
  BOARD_TILES,
  FLAP_ANIM_MS,
  LINEAGE_FLAG_VIEWER_COLOR,
  pickContrastInk,
  REMEMBER_COLS,
  REMEMBER_COUNT,
  REMEMBER_ROWS,
  rememberTileIndex,
  type StartsEngineState,
  type StartsSubMode,
} from "../../core/index.ts";

const ATLAS_COLS = 16;
const ATLAS_ROWS = 6; // 96 glyphs: ASCII 32..127
const CELL_PX = 96;

function buildGlyphAtlasCanvas(): HTMLCanvasElement {
  const c = document.createElement("canvas");
  c.width = ATLAS_COLS * CELL_PX;
  c.height = ATLAS_ROWS * CELL_PX;
  const ctx = c.getContext("2d")!;
  ctx.clearRect(0, 0, c.width, c.height);
  ctx.fillStyle = "#ffffff";
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  ctx.font = `700 ${Math.round(CELL_PX * 0.66)}px "IBM Plex Mono", ui-monospace, Menlo, monospace`;
  for (let code = 32; code < 127; code++) {
    const idx = code - 32;
    const cx = (idx % ATLAS_COLS) * CELL_PX + CELL_PX * 0.5;
    const cy = Math.floor(idx / ATLAS_COLS) * CELL_PX + CELL_PX * 0.505;
    ctx.fillText(String.fromCharCode(code), cx, cy);
  }
  return c;
}

const VERT_SRC = `#version 300 es
precision highp float;

const vec2 QUAD[6] = vec2[6](
  vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0),
  vec2(0.0, 1.0), vec2(1.0, 0.0), vec2(1.0, 1.0)
);

uniform vec2 u_grid;   // (cols, rows)
uniform float u_pad;   // normalized cell inset

layout(location = 0) in vec4 a_cur;   // r, g, b (0..1), glyphIdx (0..95)
layout(location = 1) in vec4 a_prev;  // r, g, b (0..1), prevGlyphIdx (0..95)
layout(location = 2) in vec4 a_meta;  // flipT (0..1), glow (0..1), flags, visualColRow packed

out vec2 v_uv;
out vec4 v_cur;
out vec4 v_prev;
out vec4 v_meta;

void main() {
  vec2 q = QUAD[gl_VertexID];
  float col = floor(a_meta.w / 64.0);
  float row = mod(a_meta.w, 64.0);
  vec2 cellMin = vec2(col, row) / u_grid;
  vec2 cellSize = vec2(1.0) / u_grid;
  vec2 pos = cellMin + cellSize * (vec2(u_pad) + q * (1.0 - 2.0 * u_pad));
  vec2 clip = vec2(pos.x * 2.0 - 1.0, 1.0 - pos.y * 2.0);
  gl_Position = vec4(clip, 0.0, 1.0);
  v_uv = q;
  v_cur = a_cur;
  v_prev = a_prev;
  v_meta = a_meta;
}
`;

const FRAG_SRC = `#version 300 es
precision highp float;

uniform sampler2D u_atlas;
uniform float u_cellAspect;

in vec2 v_uv;
in vec4 v_cur;
in vec4 v_prev;
in vec4 v_meta;

out vec4 o_color;

float sampleGlyph(float glyphIdx, vec2 uv) {
  if (glyphIdx < 0.5) return 0.0;
  float aspect = max(1.0, u_cellAspect);
  vec2 guv = vec2((uv.x - 0.5) * aspect + 0.5, uv.y);
  if (guv.x < 0.02 || guv.x > 0.98 || guv.y < 0.02 || guv.y > 0.98) return 0.0;
  float col = mod(glyphIdx, 16.0);
  float row = floor(glyphIdx / 16.0);
  vec2 atlasUv = (vec2(col, row) + clamp(guv, 0.04, 0.96)) / vec2(16.0, 6.0);
  return texture(u_atlas, atlasUv).a;
}

vec3 srgbToLinear(vec3 c) {
  vec3 lo = c / 12.92;
  vec3 hi = pow((c + 0.055) / 1.055, vec3(2.4));
  return mix(lo, hi, step(0.04045, c));
}

float relLuminance(vec3 c) {
  return dot(srgbToLinear(clamp(c, 0.0, 1.0)), vec3(0.2126, 0.7152, 0.0722));
}

vec3 contrastInk(vec3 bg) {
  return relLuminance(bg) > 0.1791 ? vec3(0.05, 0.06, 0.08) : vec3(0.95, 0.96, 0.94);
}

void main() {
  vec2 uv = v_uv;
  float flipT = clamp(v_meta.x, 0.0, 1.0);
  float glow = v_meta.y;
  int flags = int(v_meta.z + 0.5);
  bool outlineOnly = (flags & 1) != 0;
  bool selected = (flags & 2) != 0;

  // Rounded corner mask for authentic Solari card silhouette
  vec2 d = abs(uv - 0.5) - vec2(0.42, 0.40);
  float dist = length(max(d, 0.0)) + min(max(d.x, d.y), 0.0);
  if (dist > 0.08) discard;

  // Outline-only state for Remember mode while restoring before GET succeeds
  if (outlineOnly) {
    bool outerBorder = dist > 0.025;
    bool innerGap = dist > 0.008 && dist <= 0.025;
    float seamDist = abs(uv.y - 0.5);
    vec3 col = vec3(0.065, 0.078, 0.098);
    if (seamDist < 0.011) col = vec3(0.03, 0.035, 0.045);
    if (innerGap && selected) col = vec3(0.02, 0.03, 0.04);
    if (outerBorder) {
      col = selected ? vec3(0.486, 0.769, 1.0) : vec3(0.96, 0.65, 0.14);
    }
    o_color = vec4(col, 1.0);
    return;
  }

  // Split-flap mechanical fold math
  vec3 faceRgb = v_cur.rgb;
  float faceGlyph = v_cur.w;
  vec2 glyphUv = uv;
  float shade = 1.0;

  if (flipT < 0.999) {
    if (uv.y < 0.5) {
      if (flipT < 0.5) {
        float foldH = max(0.01, cos(flipT * 3.14159265));
        float foldTop = 0.5 - 0.5 * foldH;
        if (uv.y >= foldTop) {
          faceRgb = v_prev.rgb;
          faceGlyph = v_prev.w;
          glyphUv = vec2(uv.x, (uv.y - foldTop) / foldH);
          shade = 0.56 + 0.44 * foldH;
        } else {
          shade = 0.88 + 0.12 * (1.0 - foldH);
        }
      }
    } else {
      if (flipT < 0.5) {
        faceRgb = v_prev.rgb;
        faceGlyph = v_prev.w;
        shade = 0.90;
      } else {
        float foldH = max(0.01, cos((1.0 - flipT) * 3.14159265));
        float foldBot = 0.5 + 0.5 * foldH;
        if (uv.y <= foldBot) {
          faceRgb = v_cur.rgb;
          faceGlyph = v_cur.w;
          glyphUv = vec2(uv.x, 0.5 + (uv.y - 0.5) / foldH);
          shade = 0.72 + 0.36 * foldH;
        } else {
          faceRgb = v_prev.rgb;
          faceGlyph = v_prev.w;
          shade = 0.74;
        }
      }
    }
  }

  float cardLum = relLuminance(faceRgb);

  // Subtle vertical plastic-leaf shading + crisp lower-leaf top bevel highlight
  float leafGrad = uv.y < 0.5 ? (1.04 - uv.y * 0.14) : (0.95 + (uv.y - 0.5) * 0.08);
  vec3 col = faceRgb * shade * leafGrad;
  if (uv.y > 0.511 && uv.y < 0.528 && cardLum > 0.04) {
    col += vec3(0.03);
  }

  // Glyph overlay with WCAG linearized contrast ink
  float gAlpha = sampleGlyph(faceGlyph, glyphUv);
  vec3 ink = contrastInk(faceRgb);
  col = mix(col, ink, gAlpha * 0.94);

  // A thin outline on a card whose colour a viewer chose.
  if ((flags & 4) != 0 && dist > 0.012 && dist <= 0.045) col = ink;

  // Brief verification rim highlight on fresh PONG (suppressed on dark background cards)
  if (glow > 0.02 && cardLum > 0.06 && dist > 0.035) {
    col = mix(col, vec3(0.76, 0.90, 1.0), glow * 0.34);
  }

  // Hairline horizontal center split seam + luminance-scaled hinge pins
  float seamDist = abs(uv.y - 0.5);
  if (seamDist < 0.011) {
    bool isPin = (uv.x > 0.06 && uv.x < 0.12) || (uv.x > 0.88 && uv.x < 0.94);
    vec3 pinCol = mix(vec3(0.06, 0.07, 0.09), vec3(0.36, 0.40, 0.46), smoothstep(0.05, 0.38, cardLum));
    col = isPin ? pinCol : vec3(0.025, 0.03, 0.04);
  }

  // Double-contrast selection focus ring (visible on both dark charcoal and bright yellow/white cards)
  if (selected) {
    if (dist > 0.026) {
      col = vec3(0.486, 0.769, 1.0); // --fcvm #7cc4ff
    } else if (dist > 0.004) {
      col = vec3(0.02, 0.03, 0.04);
    }
  }

  o_color = vec4(col, 1.0);
}
`;

function compileShader(gl: WebGL2RenderingContext, type: number, src: string): WebGLShader {
  const s = gl.createShader(type)!;
  gl.shaderSource(s, src);
  gl.compileShader(s);
  if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) {
    const log = gl.getShaderInfoLog(s) ?? "shader compile error";
    gl.deleteShader(s);
    throw new Error(log);
  }
  return s;
}

const viewerColored = (state: StartsEngineState, tile: number): boolean =>
  ((state.lineages.get(tile)?.flags ?? 0) & LINEAGE_FLAG_VIEWER_COLOR) !== 0;

export class SplitFlapBoardRenderer {
  private readonly canvas: HTMLCanvasElement;
  private readonly gl: WebGL2RenderingContext | null;
  private readonly ctx2d: CanvasRenderingContext2D | null;
  private program: WebGLProgram | null = null;
  private vao: WebGLVertexArrayObject | null = null;
  private curBuf: WebGLBuffer | null = null;
  private prevBuf: WebGLBuffer | null = null;
  private metaBuf: WebGLBuffer | null = null;
  private atlasTex: WebGLTexture | null = null;
  private uGrid: WebGLUniformLocation | null = null;
  private uPad: WebGLUniformLocation | null = null;
  private uAtlas: WebGLUniformLocation | null = null;
  private uCellAspect: WebGLUniformLocation | null = null;

  private readonly curData = new Float32Array(BOARD_TILES * 4);
  private readonly prevData = new Float32Array(BOARD_TILES * 4);
  private readonly metaData = new Float32Array(BOARD_TILES * 4);
  private destroyed = false;
  readonly backend: "webgl2" | "canvas2d";

  constructor(canvas: HTMLCanvasElement, force2d = false) {
    this.canvas = canvas;
    let gl: WebGL2RenderingContext | null = null;
    if (!force2d) {
      try {
        gl = canvas.getContext("webgl2", { antialias: true, alpha: false, powerPreference: "high-performance" });
      } catch {
        gl = null;
      }
    }
    if (gl) {
      this.gl = gl;
      this.ctx2d = null;
      this.backend = "webgl2";
      this.initGl(gl);
    } else {
      this.gl = null;
      this.ctx2d = canvas.getContext("2d");
      this.backend = "canvas2d";
    }
  }

  private uploadGlyphAtlas(): void {
    const gl = this.gl;
    if (!gl || !this.atlasTex || this.destroyed) return;
    const atlasCanvas = buildGlyphAtlasCanvas();
    gl.bindTexture(gl.TEXTURE_2D, this.atlasTex);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, atlasCanvas);
  }

  private initGl(gl: WebGL2RenderingContext): void {
    const vs = compileShader(gl, gl.VERTEX_SHADER, VERT_SRC);
    const fs = compileShader(gl, gl.FRAGMENT_SHADER, FRAG_SRC);
    const prog = gl.createProgram()!;
    gl.attachShader(prog, vs);
    gl.attachShader(prog, fs);
    gl.linkProgram(prog);
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
      throw new Error(gl.getProgramInfoLog(prog) ?? "program link error");
    }
    this.program = prog;
    this.uGrid = gl.getUniformLocation(prog, "u_grid");
    this.uPad = gl.getUniformLocation(prog, "u_pad");
    this.uAtlas = gl.getUniformLocation(prog, "u_atlas");
    this.uCellAspect = gl.getUniformLocation(prog, "u_cellAspect");

    this.vao = gl.createVertexArray();
    gl.bindVertexArray(this.vao);

    const makeInstBuf = (loc: number, data: Float32Array) => {
      const buf = gl.createBuffer()!;
      gl.bindBuffer(gl.ARRAY_BUFFER, buf);
      gl.bufferData(gl.ARRAY_BUFFER, data, gl.DYNAMIC_DRAW);
      gl.enableVertexAttribArray(loc);
      gl.vertexAttribPointer(loc, 4, gl.FLOAT, false, 0, 0);
      gl.vertexAttribDivisor(loc, 1);
      return buf;
    };
    this.curBuf = makeInstBuf(0, this.curData);
    this.prevBuf = makeInstBuf(1, this.prevData);
    this.metaBuf = makeInstBuf(2, this.metaData);
    gl.bindVertexArray(null);

    const tex = gl.createTexture()!;
    gl.bindTexture(gl.TEXTURE_2D, tex);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    this.atlasTex = tex;
    this.uploadGlyphAtlas();

    // Re-bake the glyph atlas once local IBM Plex Mono 700 finishes loading.
    if (typeof document !== "undefined" && document.fonts?.ready) {
      void document.fonts.ready.then(() => {
        this.uploadGlyphAtlas();
      });
    }
  }

  resize(widthCss: number, heightCss: number, dpr: number): void {
    const w = Math.max(1, Math.round(widthCss * dpr));
    const h = Math.max(1, Math.round(heightCss * dpr));
    if (this.canvas.width !== w || this.canvas.height !== h) {
      this.canvas.width = w;
      this.canvas.height = h;
    }
  }

  /** Map pointer coordinates to the logical tile index (`0..999`), accounting for 6x6 Remember layout. */
  tileAt(clientX: number, clientY: number, mode: StartsSubMode = "ping"): number | null {
    const rect = this.canvas.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return null;
    const nx = (clientX - rect.left) / rect.width;
    const ny = (clientY - rect.top) / rect.height;
    if (nx < 0 || nx >= 1 || ny < 0 || ny >= 1) return null;
    if (mode === "remember") {
      const col = Math.min(REMEMBER_COLS - 1, Math.max(0, Math.floor(nx * REMEMBER_COLS)));
      const row = Math.min(REMEMBER_ROWS - 1, Math.max(0, Math.floor(ny * REMEMBER_ROWS)));
      return rememberTileIndex(row * REMEMBER_COLS + col);
    }
    const col = Math.min(BOARD_COLS - 1, Math.max(0, Math.floor(nx * BOARD_COLS)));
    const row = Math.min(BOARD_ROWS - 1, Math.max(0, Math.floor(ny * BOARD_ROWS)));
    return row * BOARD_COLS + col;
  }

  render(state: StartsEngineState, playoutCoordMs: number, reducedMotion: boolean): void {
    const rememberMode = state.mode === "remember";
    const cols = rememberMode ? REMEMBER_COLS : BOARD_COLS;
    const rows = rememberMode ? REMEMBER_ROWS : BOARD_ROWS;
    const count = rememberMode ? REMEMBER_COUNT : BOARD_TILES;

    if (this.gl && this.program && this.vao) {
      for (let idx = 0; idx < count; idx++) {
        const tileIdx = rememberMode ? rememberTileIndex(idx) : idx;
        const visCol = rememberMode ? idx % REMEMBER_COLS : idx % BOARD_COLS;
        const visRow = rememberMode ? Math.floor(idx / REMEMBER_COLS) : Math.floor(idx / BOARD_COLS);
        const t = state.tiles[tileIdx]!;
        const o = idx * 4;
        const ageMs = playoutCoordMs - t.flipAtMs;
        const flipT = reducedMotion || ageMs < 0 ? 1.0 : Math.min(1.0, ageMs / FLAP_ANIM_MS);
        const glow = ageMs >= 0 && ageMs < 220 ? 1.0 - ageMs / 220 : 0.0;
        let flags = 0;
        if (t.outlineOnly) flags |= 1;
        if (state.selectedTile === tileIdx) flags |= 2;
        if (rememberMode && viewerColored(state, tileIdx)) flags |= 4;

        this.curData[o] = t.r / 255;
        this.curData[o + 1] = t.g / 255;
        this.curData[o + 2] = t.b / 255;
        this.curData[o + 3] = t.glyph > 32 && t.glyph < 127 ? t.glyph - 32 : 0;

        this.prevData[o] = t.prevR / 255;
        this.prevData[o + 1] = t.prevG / 255;
        this.prevData[o + 2] = t.prevB / 255;
        this.prevData[o + 3] = t.prevGlyph > 32 && t.prevGlyph < 127 ? t.prevGlyph - 32 : 0;

        this.metaData[o] = flipT;
        this.metaData[o + 1] = glow;
        this.metaData[o + 2] = flags;
        this.metaData[o + 3] = visCol * 64 + visRow;
      }

      const gl = this.gl;
      gl.viewport(0, 0, this.canvas.width, this.canvas.height);
      gl.clearColor(0.032, 0.038, 0.048, 1.0);
      gl.clear(gl.COLOR_BUFFER_BIT);
      gl.useProgram(this.program);
      gl.uniform2f(this.uGrid, cols, rows);
      gl.uniform1f(this.uPad, rememberMode ? 0.048 : 0.065);
      const cellAspect = (this.canvas.width / cols) / Math.max(1, this.canvas.height / rows);
      gl.uniform1f(this.uCellAspect, cellAspect);
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, this.atlasTex);
      gl.uniform1i(this.uAtlas, 0);

      const uploadLen = count * 4;
      gl.bindBuffer(gl.ARRAY_BUFFER, this.curBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, this.curData.subarray(0, uploadLen));
      gl.bindBuffer(gl.ARRAY_BUFFER, this.prevBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, this.prevData.subarray(0, uploadLen));
      gl.bindBuffer(gl.ARRAY_BUFFER, this.metaBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, this.metaData.subarray(0, uploadLen));

      gl.bindVertexArray(this.vao);
      gl.drawArraysInstanced(gl.TRIANGLES, 0, 6, count);
      gl.bindVertexArray(null);
      return;
    }

    // Canvas2D fallback (crisp on software / headless browsers, with lightweight flip fold)
    const ctx = this.ctx2d;
    if (!ctx) return;
    const cw = this.canvas.width;
    const ch = this.canvas.height;
    ctx.fillStyle = "#080a0d";
    ctx.fillRect(0, 0, cw, ch);
    const cellW = cw / cols;
    const cellH = ch / rows;
    const padX = Math.max(1, cellW * (rememberMode ? 0.05 : 0.07));
    const padY = Math.max(1, cellH * (rememberMode ? 0.05 : 0.07));
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.font = `700 ${Math.max(8, Math.floor(Math.min(cellW, cellH) * 0.62))}px "IBM Plex Mono", ui-monospace, monospace`;

    for (let idx = 0; idx < count; idx++) {
      const tileIdx = rememberMode ? rememberTileIndex(idx) : idx;
      const visCol = rememberMode ? idx % REMEMBER_COLS : idx % BOARD_COLS;
      const visRow = rememberMode ? Math.floor(idx / REMEMBER_COLS) : Math.floor(idx / BOARD_COLS);
      const t = state.tiles[tileIdx]!;
      const x = visCol * cellW + padX;
      const y = visRow * cellH + padY;
      const w = Math.max(1, cellW - padX * 2);
      const h = Math.max(1, cellH - padY * 2);
      const selected = state.selectedTile === tileIdx;

      if (t.outlineOnly) {
        ctx.fillStyle = "#10141a";
        ctx.fillRect(x, y, w, h);
        ctx.strokeStyle = selected ? "#7cc4ff" : "#f5a524";
        ctx.lineWidth = Math.max(1.5, Math.min(3, w * 0.06));
        ctx.strokeRect(x + 1, y + 1, Math.max(1, w - 2), Math.max(1, h - 2));
        continue;
      }

      const ageMs = playoutCoordMs - t.flipAtMs;
      const flipT = reducedMotion || ageMs < 0 ? 1.0 : Math.min(1.0, ageMs / FLAP_ANIM_MS);
      const midY = y + h * 0.5;
      const topR = flipT < 0.5 ? t.prevR : t.r;
      const topG = flipT < 0.5 ? t.prevG : t.g;
      const topB = flipT < 0.5 ? t.prevB : t.b;
      const botR = flipT < 0.5 ? t.prevR : t.r;
      const botG = flipT < 0.5 ? t.prevG : t.g;
      const botB = flipT < 0.5 ? t.prevB : t.b;

      // Upper half shows new face behind fold; lower half shows previous until fold crosses 0.5
      ctx.fillStyle = `rgb(${t.r}, ${t.g}, ${t.b})`;
      ctx.fillRect(x, y, w, h * 0.5);
      ctx.fillStyle = `rgb(${botR}, ${botG}, ${botB})`;
      ctx.fillRect(x, midY, w, h * 0.5);

      if (flipT < 1.0) {
        if (flipT < 0.5) {
          const foldH = Math.max(1, Math.cos(flipT * Math.PI) * h * 0.5);
          ctx.fillStyle = `rgb(${Math.round(topR * 0.8)}, ${Math.round(topG * 0.8)}, ${Math.round(topB * 0.8)})`;
          ctx.fillRect(x, midY - foldH, w, foldH);
        } else {
          const foldH = Math.max(1, Math.cos((1 - flipT) * Math.PI) * h * 0.5);
          ctx.fillStyle = `rgb(${t.r}, ${t.g}, ${t.b})`;
          ctx.fillRect(x, midY, w, foldH);
        }
      }

      if (t.glyph > 32 && t.glyph < 127) {
        ctx.fillStyle = pickContrastInk(t.r, t.g, t.b);
        ctx.fillText(String.fromCharCode(t.glyph), x + w * 0.5, y + h * 0.51);
      }

      // Hairline split seam
      ctx.fillStyle = "rgba(6, 8, 12, 0.82)";
      ctx.fillRect(x, midY - 0.5, w, Math.max(1, h * 0.024));

      if (rememberMode && viewerColored(state, tileIdx)) {
        ctx.strokeStyle = pickContrastInk(t.r, t.g, t.b);
        ctx.lineWidth = Math.max(1.5, w * 0.03);
        ctx.strokeRect(x + w * 0.06, y + h * 0.06, w * 0.88, h * 0.88);
      }

      if (selected) {
        ctx.strokeStyle = "#06080c";
        ctx.lineWidth = 4;
        ctx.strokeRect(x + 1, y + 1, Math.max(1, w - 2), Math.max(1, h - 2));
        ctx.strokeStyle = "#7cc4ff";
        ctx.lineWidth = 2;
        ctx.strokeRect(x + 1, y + 1, Math.max(1, w - 2), Math.max(1, h - 2));
      }
    }
  }

  destroy(): void {
    this.destroyed = true;
    const gl = this.gl;
    if (!gl) return;
    if (this.atlasTex) gl.deleteTexture(this.atlasTex);
    if (this.curBuf) gl.deleteBuffer(this.curBuf);
    if (this.prevBuf) gl.deleteBuffer(this.prevBuf);
    if (this.metaBuf) gl.deleteBuffer(this.metaBuf);
    if (this.vao) gl.deleteVertexArray(this.vao);
    if (this.program) gl.deleteProgram(this.program);
  }
}
