// TruongPaper clean-room implementation of the stock "vhs" effect interface.
#include "common.h"

varying vec2 v_TexCoord;

uniform sampler2D g_Texture0; // {"material":"framebuffer","label":"ui_editor_properties_framebuffer","hidden":true}
uniform float g_Time;
uniform vec4 g_Texture0Resolution;
uniform float g_Strength; // {"material":"strength","label":"ui_editor_properties_strength","default":0.5,"range":[0, 1]}
uniform float g_Speed; // {"material":"speed","label":"ui_editor_properties_speed","default":1,"range":[0, 5]}

// Local hash copy (renamed from the bundled common.h tpHash12): a
// higher-priority project `common.h` shadows the bundled one and
// carries no tp* helpers, so this effect must not depend on them.
float tpVhsHash12(vec2 p) {
	vec3 p3 = fract(vec3(p.xyx) * 0.1031);
	p3 += dot(p3, p3.yzx + 33.33);
	return fract((p3.x + p3.y) * p3.z);
}

// Tape look: line jitter, a rolling tracking band, colour bleed, scanlines and noise.
void main() {
	// Wrap the phase: t feeds the 30 Hz tick hash, the fract() band
	// (period 10 in t) and the grain hash — 3600 s is a whole number
	// of ticks (108000) and band cycles (360), so both phased uses
	// are exact across the wrap, and the hash inputs stay in the
	// well-conditioned range instead of decaying with g_Time.
	float t = mod(g_Time * g_Speed, 3600.0);
	float lines = max(g_Texture0Resolution.w, 1.0) * 0.5;
	float row = floor(v_TexCoord.y * lines);
	float jitter = (tpVhsHash12(vec2(row, floor(t * 30.0))) - 0.5) * 0.004;
	float band = 1.0 - smoothstep(0.0, 0.08, abs(fract(v_TexCoord.y - t * 0.1) - 0.5));
	vec2 uv = v_TexCoord + vec2((jitter + band * 0.01) * g_Strength, 0.0);
	float bleed = 0.003 * g_Strength;
	vec4 color = texSample2D(g_Texture0, uv);
	color.r = texSample2D(g_Texture0, uv + vec2(bleed, 0.0)).r;
	color.b = texSample2D(g_Texture0, uv - vec2(bleed, 0.0)).b;
	float scan = 0.85 + 0.15 * sin(v_TexCoord.y * lines * M_PI_2);
	float grain = tpVhsHash12(v_TexCoord * 911.0 + t) - 0.5;
	color.rgb = mix(color.rgb, color.rgb * scan + grain * 0.15, g_Strength);
	gl_FragColor = color;
}
