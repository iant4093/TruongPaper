// TruongPaper clean-room implementation of the stock "clouds" effect interface.
#include "common.h"

varying vec2 v_TexCoord;

uniform sampler2D g_Texture0; // {"material":"framebuffer","label":"ui_editor_properties_framebuffer","hidden":true}
uniform sampler2D g_Texture1; // {"material":"mask","label":"ui_editor_properties_opacity_mask","mode":"opacitymask","default":"util/white","paintdefaultcolor":"0 0 0 1"}
uniform float g_Time;
uniform vec4 g_Texture0Resolution;
uniform vec3 g_CloudColor; // {"material":"color","label":"ui_editor_properties_color","default":"1 1 1","type":"color"}
uniform float g_Density; // {"material":"density","label":"ui_editor_properties_density","default":0.5,"range":[0, 1]}
uniform float g_Speed; // {"material":"speed","label":"ui_editor_properties_speed","default":0.02,"range":[0, 0.5]}
uniform float g_Scale; // {"material":"scale","label":"ui_editor_properties_scale","default":3,"range":[0.1, 20]}
uniform float g_CloudAlpha; // {"material":"alpha","label":"ui_editor_properties_alpha","default":1,"range":[0, 1]}

// Local noise copies (renamed from the bundled common.h tp* helpers):
// a higher-priority project `common.h` shadows the bundled one and
// carries no tp* helpers, so this effect must not depend on them.
float tpCloudsHash12(vec2 p) {
	vec3 p3 = fract(vec3(p.xyx) * 0.1031);
	p3 += dot(p3, p3.yzx + 33.33);
	return fract((p3.x + p3.y) * p3.z);
}

float tpCloudsValueNoise(vec2 p) {
	vec2 i = floor(p);
	vec2 f = fract(p);
	vec2 u = f * f * (3.0 - 2.0 * f);
	float a = tpCloudsHash12(i);
	float b = tpCloudsHash12(i + vec2(1.0, 0.0));
	float c = tpCloudsHash12(i + vec2(0.0, 1.0));
	float d = tpCloudsHash12(i + vec2(1.0, 1.0));
	return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

float tpCloudsFbmNoise(vec2 p) {
	return 0.65 * tpCloudsValueNoise(p) + 0.35 * tpCloudsValueNoise(p * 2.07 + 17.3);
}

// Procedural drifting cloud layer painted over the image.
void main() {
	vec4 color = texSample2D(g_Texture0, v_TexCoord);
	float aspect = g_Texture0Resolution.z / max(g_Texture0Resolution.w, 1.0);
	// Wrap the drift: the fract-based value-noise hash loses
	// precision as the drifted coordinate grows unbounded with
	// g_Time over a long session. 256 drift units keeps the hash
	// input well-conditioned (the noise pattern jumps at the wrap,
	// like the other effects' phase wraps).
	float drift = mod(g_Time * g_Speed, 256.0);
	vec2 p = v_TexCoord * vec2(aspect, 1.0) * g_Scale + vec2(drift, 0.0);
	float n = tpCloudsFbmNoise(p) * 0.6 + tpCloudsFbmNoise(p * 2.3 - vec2(drift * 0.5, 0.0)) * 0.4;
	float cover = smoothstep(1.0 - g_Density, 1.0 - g_Density + 0.35, n);
	float amount = cover * g_CloudAlpha * texSample2D(g_Texture1, v_TexCoord).r;
	color.rgb = mix(color.rgb, g_CloudColor, amount);
	color.a = max(color.a, amount);
	gl_FragColor = color;
}
