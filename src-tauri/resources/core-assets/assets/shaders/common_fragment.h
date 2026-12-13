// TruongPaper clean-room replacement for the Wallpaper Engine "common_fragment.h" include:
// small fragment-stage helpers shared by effects.
#ifndef TP_COMMON_FRAGMENT_H
#define TP_COMMON_FRAGMENT_H

// Texture-format ids (`TEX0FORMAT` combo values, matching the `.tex` header
// format enum): stock effect shaders branch on these to convert samples
// from the reduced-precision formats Wallpaper Engine uploads.
#ifndef FORMAT_RGBA8888
#define FORMAT_RGBA8888 0
#define FORMAT_RGBA8 0
#define FORMAT_DXT5 4
#define FORMAT_DXT3 6
#define FORMAT_DXT1 7
#define FORMAT_RG88 8
#define FORMAT_R8 9
#endif

#ifndef TEX0FORMAT
#define TEX0FORMAT FORMAT_RGBA8888
#endif

// An R8 sample carries one grayscale channel: expand it to an opaque
// grey (the height/mask data R8 textures hold), discarding the absent
// channels the reduced upload leaves undefined.
vec4 ConvertSampleR8(vec4 sample) {
    return vec4(sample.r, sample.r, sample.r, 1.0);
}

// Reconstructs the z component of a tangent-space normal packed in the
// rg channels of an RG88 texture (xy stored remapped to 0..1), leaving
// the stored channels' meaning untouched for non-normal data paths that
// only branch here on the RG88 id.
vec4 ConvertSampleRG88(vec4 sample) {
    vec2 xy = sample.rg * 2.0 - 1.0;
    float z = sqrt(clamp(1.0 - dot(xy, xy), 0.0, 1.0));
    return vec4(sample.rg, z * 0.5 + 0.5, sample.a);
}

// Converts a `g_Texture0` sample for the texture's declared format.
vec4 ConvertTexture0Format(vec4 sample) {
#if TEX0FORMAT == FORMAT_R8
    return ConvertSampleR8(sample);
#elif TEX0FORMAT == FORMAT_RG88
    return ConvertSampleRG88(sample);
#else
    return sample;
#endif
}

// Unpacks a tangent-space normal stored remapped to 0..1 per component
// (`xy` in rg, `z` in b): xy back to -1..1, z rebuilt from the unit
// sphere so a flat (0.5, 0.5, 1) texel stays the +z axis.
vec3 DecompressNormal(vec3 compressed) {
    vec2 xy = compressed.xy * 2.0 - 1.0;
    float z = sqrt(clamp(1.0 - dot(xy, xy), 0.0, 1.0));
    return normalize(vec3(xy, z));
}

vec3 DecompressNormal(vec4 compressed) {
    return DecompressNormal(compressed.rgb);
}

// `DecompressNormal` keeping the source alpha as a mask (the packed
// normal textures carry their coverage in alpha).
vec4 DecompressNormalWithMask(vec4 compressed) {
    return vec4(DecompressNormal(compressed.rgb), compressed.a);
}

vec4 DecompressNormalWithMask(vec3 compressed, float mask) {
    return vec4(DecompressNormal(compressed), mask);
}

// Perceptual luminance of a colour.
float tpLuminance(vec3 rgb) {
    return dot(rgb, vec3(0.2126, 0.7152, 0.0722));
}

// Maps a 0..1 value through a two-colour gradient.
vec3 tpGradient2(vec3 a, vec3 b, float t) {
    return mix(a, b, clamp(t, 0.0, 1.0));
}

#endif
