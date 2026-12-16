// Instanced WebGL2 Solari split-flap board renderer (1,000 cards in 1 draw call) with
// automatic Canvas2D fallback. Draws realistic folding flaps with center split seam,
// metallic hinge pins, crisp monospace glyph atlas, and empty-outline Remember proof state.

import {
  BOARD_TILES,
  boardDimensions,
  FLAP_ANIM_MS,
  tileToVisualCell,
  visualCellToTile,
  type StartsEngineState,
} from "../../core/index.ts";

const ATLAS_COLS = 16;
const ATLAS_ROWS = 6; // 96 glyphs: ASCII 32..127
const CELL_PX = 48;

function buildGlyphAtlasCanvas(): HTMLCanvasElement {
  const c = document.createElement("canvas");
  c.width = ATLAS_COLS * CELL_PX;
  c.height = ATLAS_ROWS * CELL_PX;
  const ctx = c.getContext("2d")!;
  ctx.clearRect(0, 0, c.width, c.height);
  ctx.fillStyle = "#ffffff";
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  ctx.font = `700 ${Math.round(CELL_PX * 0.68)}px "IBM Plex Mono", ui-monospace, Menlo, monospace`;
  for (let code = 32; code < 127; code++) {
    const idx = code - 32;
    const cx = (idx % ATLAS_COLS) * CELL_PX + CELL_PX * 0.5;
    const cy = Math.floor(idx / ATLAS_COLS) * CELL_PX + CELL_PX * 0.54;
    ctx.fillText(String.fromCharCode(code), cx, cy);
  }
  return c;
}

const VERT_SRC = `#version 300 es
precision highp float;

// Unit quad vertices (0..1)
const vec2 QUAD[6] = vec2[6](
  vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0),
  vec2(0.0, 1.0), vec2(1.0, 0.0), vec2(1.0, 1.0)
);

uniform vec2 u_grid;   // (cols, rows)
uniform float u_pad;   // normalized cell inset

// Per-instance attributes (4 floats each)
layout(location = 0) in vec4 a_cur;   // r, g, b (0..1), glyphIdx (0..95)
layout(location = 1) in vec4 a_prev;  // r, g, b (0..1), prevGlyphIdx (0..95)
layout(location = 2) in vec4 a_meta;  // flipT (0..1), glow (0..1), flags (outline/selected), visualColRow packed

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

in vec2 v_uv;
in vec4 v_cur;
in vec4 v_prev;
in vec4 v_meta;

out vec4 o_color;

float sampleGlyph(float glyphIdx, vec2 uv) {
  if (glyphIdx < 0.5) return 0.0;
  float col = mod(glyphIdx, 16.0);
  float row = floor(glyphIdx / 16.0);
  vec2 atlasUv = (vec2(col, row) + clamp(uv, 0.04, 0.96)) / vec2(16.0, 6.0);
  return texture(u_atlas, atlasUv).a;
}

vec3 contrastInk(vec3 bg) {
  float lum = dot(bg, vec3(0.299, 0.587, 0.114));
  return lum > 0.55 ? vec3(0.06, 0.07, 0.09) : vec3(0.96, 0.96, 0.93);
}

void main() {
  vec2 uv = v_uv;
  float flipT = clamp(v_meta.x, 0.0, 1.0);
  float glow = v_meta.y;
  int flags = int(v_meta.z + 0.5);
  bool outlineOnly = (flags & 1) != 0;
  bool selected = (flags & 2) != 0;
  bool dimmed = (flags & 4) != 0;

  // Rounded corner mask for authentic Solari card silhouette
  vec2 d = abs(uv - 0.5) - vec2(0.42, 0.40);
  float dist = length(max(d, 0.0)) + min(max(d.x, d.y), 0.0);
  if (dist > 0.08) discard;

  // Outline-only state for Remember mode while restoring before GET succeeds
  if (outlineOnly) {
    bool border = dist > 0.015;
    vec3 col = border ? mix(vec3(0.96, 0.65, 0.14), vec3(0.42, 0.46, 0.56), 0.25) : vec3(0.07, 0.08, 0.10);
    if (selected && border) col = vec3(1.0, 0.85, 0.30);
    o_color = vec4(col, 1.0);
    return;
  }

  // Split-flap mechanical fold math:
  // Top half (uv.y < 0.5): new face behind; for flipT < 0.5, old top flap folds down toward center.
  // Bottom half (uv.y >= 0.5): old face behind; for flipT >= 0.5, new bottom flap unfolds down.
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
          shade = 0.52 + 0.48 * foldH;
        } else {
          // Slight cast shadow onto newly revealed top half
          shade = 0.86 + 0.14 * (1.0 - foldH);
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
          shade = 0.68 + 0.42 * foldH; // brief specular flash as leaf lands
        } else {
          faceRgb = v_prev.rgb;
          faceGlyph = v_prev.w;
          shade = 0.72;
        }
      }
    }
  }

  if (dimmed) {
    faceRgb *= 0.14;
  }

  // Subtle vertical gradient across upper/lower plastic flap
  float leafGrad = uv.y < 0.5 ? (1.05 - uv.y * 0.16) : (0.94 + (uv.y - 0.5) * 0.10);
  vec3 col = faceRgb * shade * leafGrad;

  // Glyph overlay
  float gAlpha = sampleGlyph(faceGlyph, glyphUv);
  vec3 ink = contrastInk(faceRgb);
  col = mix(col, ink * (dimmed ? 0.45 : 1.0), gAlpha * 0.92);

  // Brief verification rim highlight on fresh PONG
  if (glow > 0.02 && dist > 0.03) {
    col = mix(col, vec3(1.0, 0.96, 0.82), glow * 0.45);
  }

  // Horizontal center split seam + metallic hinge pins
  float seamDist = abs(uv.y - 0.5);
  if (seamDist < 0.028) {
    bool isPin = (uv.x > 0.05 && uv.x < 0.13) || (uv.x > 0.87 && uv.x < 0.95);
    col = isPin ? vec3(0.45, 0.48, 0.54) : vec3(0.04, 0.05, 0.06);
  }

  // Selected card focus ring
  if (selected && dist > 0.022) {
    col = vec3(1.0, 0.82, 0.25);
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

  private readonly curData = new Float32Array(BOARD_TILES * 4);
  private readonly prevData = new Float32Array(BOARD_TILES * 4);
  private readonly metaData = new Float32Array(BOARD_TILES * 4);
  private portrait = false;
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

    const atlasCanvas = buildGlyphAtlasCanvas();
    const tex = gl.createTexture()!;
    gl.bindTexture(gl.TEXTURE_2D, tex);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, atlasCanvas);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    this.atlasTex = tex;
  }

  resize(widthCss: number, heightCss: number, dpr: number, portrait: boolean): void {
    this.portrait = portrait;
    const w = Math.max(1, Math.round(widthCss * dpr));
    const h = Math.max(1, Math.round(heightCss * dpr));
    if (this.canvas.width !== w || this.canvas.height !== h) {
      this.canvas.width = w;
      this.canvas.height = h;
    }
  }

  tileAt(clientX: number, clientY: number): number | null {
    const rect = this.canvas.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return null;
    const nx = (clientX - rect.left) / rect.width;
    const ny = (clientY - rect.top) / rect.height;
    if (nx < 0 || nx >= 1 || ny < 0 || ny >= 1) return null;
    const { cols, rows } = boardDimensions(this.portrait);
    const col = Math.min(cols - 1, Math.max(0, Math.floor(nx * cols)));
    const row = Math.min(rows - 1, Math.max(0, Math.floor(ny * rows)));
    return visualCellToTile(col, row, this.portrait);
  }

  render(state: StartsEngineState, playoutCoordMs: number, reducedMotion: boolean): void {
    const { cols, rows } = boardDimensions(this.portrait);
    const rememberMode = state.mode === "remember";

    if (this.gl && this.program && this.vao) {
      for (let i = 0; i < BOARD_TILES; i++) {
        const t = state.tiles[i]!;
        const o = i * 4;
        const vis = tileToVisualCell(i, this.portrait);
        const ageMs = playoutCoordMs - t.flipAtMs;
        const flipT = reducedMotion || ageMs < 0 ? 1.0 : Math.min(1.0, ageMs / FLAP_ANIM_MS);
        const glow = ageMs >= 0 && ageMs < 240 ? 1.0 - ageMs / 240 : 0.0;
        const dimmed = rememberMode && !state.lineages.has(i);
        let flags = 0;
        if (t.outlineOnly) flags |= 1;
        if (state.selectedTile === i) flags |= 2;
        if (dimmed) flags |= 4;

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
        this.metaData[o + 3] = vis.col * 64 + vis.row;
      }

      const gl = this.gl;
      gl.viewport(0, 0, this.canvas.width, this.canvas.height);
      gl.clearColor(0.055, 0.062, 0.075, 1.0);
      gl.clear(gl.COLOR_BUFFER_BIT);
      gl.useProgram(this.program);
      gl.uniform2f(this.uGrid, cols, rows);
      gl.uniform1f(this.uPad, 0.075);
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, this.atlasTex);
      gl.uniform1i(this.uAtlas, 0);

      gl.bindBuffer(gl.ARRAY_BUFFER, this.curBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, this.curData);
      gl.bindBuffer(gl.ARRAY_BUFFER, this.prevBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, this.prevData);
      gl.bindBuffer(gl.ARRAY_BUFFER, this.metaBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, this.metaData);

      gl.bindVertexArray(this.vao);
      gl.drawArraysInstanced(gl.TRIANGLES, 0, 6, BOARD_TILES);
      gl.bindVertexArray(null);
      return;
    }

    // Canvas2D fallback (always crisp on software / headless browsers)
    const ctx = this.ctx2d;
    if (!ctx) return;
    const cw = this.canvas.width;
    const ch = this.canvas.height;
    ctx.fillStyle = "#0e1013";
    ctx.fillRect(0, 0, cw, ch);
    const cellW = cw / cols;
    const cellH = ch / rows;
    const padX = Math.max(1, cellW * 0.08);
    const padY = Math.max(1, cellH * 0.08);
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.font = `700 ${Math.max(8, Math.floor(Math.min(cellW, cellH) * 0.62))}px "IBM Plex Mono", monospace`;

    for (let i = 0; i < BOARD_TILES; i++) {
      const t = state.tiles[i]!;
      const vis = tileToVisualCell(i, this.portrait);
      const x = vis.col * cellW + padX;
      const y = vis.row * cellH + padY;
      const w = Math.max(1, cellW - padX * 2);
      const h = Math.max(1, cellH - padY * 2);
      const dimmed = rememberMode && !state.lineages.has(i);
      if (t.outlineOnly) {
        ctx.fillStyle = "#12151a";
        ctx.fillRect(x, y, w, h);
        ctx.strokeStyle = state.selectedTile === i ? "#ffd84d" : "#f5a623";
        ctx.lineWidth = Math.max(1, w * 0.08);
        ctx.strokeRect(x, y, w, h);
        continue;
      }
      const mult = dimmed ? 0.14 : 1;
      ctx.fillStyle = `rgb(${Math.round(t.r * mult)}, ${Math.round(t.g * mult)}, ${Math.round(t.b * mult)})`;
      ctx.fillRect(x, y, w, h);
      if (t.glyph > 32 && t.glyph < 127) {
        const lum = 0.299 * t.r + 0.587 * t.g + 0.114 * t.b;
        ctx.fillStyle = lum > 140 ? "#101216" : "#f5f5ef";
        ctx.fillText(String.fromCharCode(t.glyph), x + w * 0.5, y + h * 0.54);
      }
      // Split seam
      ctx.fillStyle = "rgba(8, 10, 12, 0.8)";
      ctx.fillRect(x, y + h * 0.48, w, Math.max(1, h * 0.05));
      if (state.selectedTile === i) {
        ctx.strokeStyle = "#ffd84d";
        ctx.lineWidth = 2;
        ctx.strokeRect(x, y, w, h);
      }
    }
  }

  destroy(): void {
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
