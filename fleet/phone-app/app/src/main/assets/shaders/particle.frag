// Premultiplied alpha: alpha 0 adds light, alpha 1 covers.
in vec2 v_uv;
in vec4 v_col;
in float v_shape;
out vec4 o;

// How much light a bubble adds. Bubbles used to cover what was behind them with a fractional
// alpha; 0.35 makes a ring over the trees about as bright as it was.
const float BUBBLE_LIGHT = 0.35;

// Every particle leaves the blend exact: alpha is 0 (adds) or 1 (covers), and the colour is a
// whole number of 8-bit levels. Where particles overlap, the T4 does not always blend their
// fragments to one result: one frame captured 89 times came out 1 level apart at 3 pixels of
// overlapping bubbles once (#2550). A blend rounds to 8 bits, so with a fractional alpha or a
// colour between levels the result depends on the order and grouping of the blends; with these
// outputs every order of added light, and every grouping, gives the same levels.
vec4 emit(vec3 rgb, float cover) {
    return vec4(floor(clamp(rgb, 0.0, 1.0) * 255.0 + 0.5) / 255.0, cover);
}

void main() {
    float r = length(v_uv);
    if (v_shape < 0.5) {
        o = emit(tone(v_col.rgb), 1.0);
    } else if (v_shape < 1.5) {
        if (r > 1.0) discard;
        float ring = smoothstep(0.72, 0.93, r) * (1.0 - smoothstep(0.93, 1.0, r));
        float hi = 1.0 - smoothstep(0.0, 0.22, length(v_uv - vec2(-0.38, 0.38)));
        float a = clamp(ring * 0.8 + hi * 0.9 + 0.06, 0.0, 1.0) * v_col.a;
        o = emit(tone(v_col.rgb * 1.4) * a * BUBBLE_LIGHT, 0.0);
    } else if (v_shape < 2.5) {
        float g = exp(-r * r * 5.0) * (1.0 - smoothstep(0.8, 1.0, r));
        o = emit(tone(v_col.rgb) * g, 0.0);
    } else {
        float d = min(abs(v_uv.x), abs(v_uv.y));
        float g = (1.0 - smoothstep(0.0, 0.14, d)) * (1.0 - r) + exp(-r * r * 12.0);
        o = emit(tone(v_col.rgb) * clamp(g, 0.0, 1.0), 0.0);
    }
}
