// TruongPaper clean-room implementation of the stock "foliagesway" effect interface.
#include "common.h"

varying vec2 v_TexCoord;

uniform sampler2D g_Texture0; // {"material":"framebuffer","label":"ui_editor_properties_framebuffer","hidden":true}
uniform sampler2D g_Texture1; // {"material":"mask","label":"ui_editor_properties_opacity_mask","mode":"opacitymask","default":"util/white","paintdefaultcolor":"0 0 0 1"}
uniform float g_Time;
uniform float g_Speed; // {"material":"speed","label":"ui_editor_properties_speed","default":1,"range":[0, 10]}
uniform float g_Strength; // {"material":"strength","label":"ui_editor_properties_strength","default":0.01,"range":[0, 0.1]}
uniform float g_Scale; // {"material":"scale","label":"ui_editor_properties_scale","default":3,"range":[0.1, 20]}
uniform float g_Direction; // {"material":"direction","label":"ui_editor_properties_direction","default":1.57079632679,"direction":true}

// Local noise copies (renamed from the bundled common.h tp* helpers):
// a higher-priority project `common.h` shadows the bundled one and
// carries no tp* helpers, so this effect must not depend on them.
float tpFoliageHash12(vec2 p) {
	vec3 p3 = fract(vec3(p.xyx) * 0.1031);
	p3 += dot(p3, p3.yzx + 33.33);
	return fract((p3.x + p3.y) * p3.z);
}

float tpFoliageValueNoise(vec2 p) {
	vec2 i = floor(p);
	vec2 f = fract(p);
	vec2 u = f * f * (3.0 - 2.0 * f);
	float a = tpFoliageHash12(i);
	float b = tpFoliageHash12(i + vec2(1.0, 0.0));
	float c = tpFoliageHash12(i + vec2(0.0, 1.0));
	float d = tpFoliageHash12(i + vec2(1.0, 1.0));
	return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

// Gusts of wind: neighbouring leaves swing with slightly different timing (noise phase).
void main() {
	float mask = texSample2D(g_Texture1, v_TexCoord).r;
	float phase = tpFoliageValueNoise(v_TexCoord * g_Scale) * M_PI_2;
	// Wrap `t` at 20π: the joint period of sin(t) and sin(2.3t)
	// (10 turns of the first, 23 of the second), so both terms are
	// unchanged while long sessions keep float precision.
	float t = mod(g_Time * g_Speed, 62.8318530718);
	float sway = sin(t + phase) * 0.7 + sin(t * 2.3 + phase * 1.7) * 0.3;
	vec2 dir = rotateVec2(vec2(0.0, 1.0), g_Direction);
	gl_FragColor = texSample2D(g_Texture0, v_TexCoord + dir * (sway * g_Strength * mask));
}
