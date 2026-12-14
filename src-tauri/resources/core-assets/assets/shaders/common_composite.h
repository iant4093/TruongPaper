#ifndef TRUONGPAPER_COMPOSITE_GLSL
#define TRUONGPAPER_COMPOSITE_GLSL
// Clean-room composite helpers used by two-stage effects (blur/combine): the processed result
// ("layer") is merged with the original image ("base") according to the COMPOSITE combo.
#include "common_blending.h"

#ifndef COMPOSITE
#define COMPOSITE 0
#endif
#ifndef COMPOSITEMONO
#define COMPOSITEMONO 0
#endif
#ifndef BLENDMODE
#define BLENDMODE 0
#endif

// Composite-pass uniforms (WE `common_composite.h` interface): the combine
// pass's material sets them per pass (alpha multiplier, pixel offset of the
// processed texture, colour tint).
uniform float g_CompositeAlpha; // {"default":1.0}
uniform vec2 g_CompositeOffset; // {"default":"0 0"}
uniform vec3 g_CompositeColor; // {"default":"1 1 1","type":"color"}

// Sampling offset for the processed texture: `g_CompositeOffset` is authored
// in pixels, so converting by the texture resolution moves the sample by
// exactly that many texels in both halves' shared coordinate space.
vec2 ApplyCompositeOffset(vec2 coords, vec2 resolution) {
    return coords + g_CompositeOffset / max(resolution, vec2(1.0));
}

vec4 ApplyComposite(vec4 base, vec4 layer) {
#if COMPOSITEMONO
    layer.rgb = vec3(dot(layer.rgb, vec3(0.299, 0.587, 0.114)));
#endif
    vec4 result;
#if COMPOSITE == 1
    vec3 rgb = ApplyBlending(BLENDMODE, base.rgb, layer.rgb, 1.0);
    result = vec4(mix(base.rgb, rgb, layer.a), max(base.a, layer.a));
#elif COMPOSITE == 2
    float a = base.a + layer.a * (1.0 - base.a);
    vec3 rgb = (base.rgb * base.a + layer.rgb * layer.a * (1.0 - base.a)) / max(a, 0.0001);
    result = vec4(rgb, a);
#elif COMPOSITE == 3
    // Cutout (WE blur docs): only the part of the layer OUTSIDE the
    // base's coverage shows — the base coverage is removed from the
    // layer alpha (clamped at zero), so the interior of the base stays
    // untouched and only the outline the effect grew beyond it is
    // drawn, in the layer's colour.
    result = layer;
    result.a = max(layer.a - base.a, 0.0);
#else
    result = layer;
#endif
    result.rgb *= g_CompositeColor;
    result.a *= g_CompositeAlpha;
    return result;
}
#endif
