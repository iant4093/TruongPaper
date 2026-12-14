// TruongPaper clean-room replacement for the Wallpaper Engine "common_fragment.h" include:
// small fragment-stage helpers shared by effects.
#ifndef TP_COMMON_FRAGMENT_H
#define TP_COMMON_FRAGMENT_H

// Texture-format ids (`TEX0FORMAT` combo values, matching the `.tex` header
// format enum): stock effect shaders branch on these to convert samples
// from the reduced-precision formats Wallpaper Engine uploads.
#ifndef FORMAT_RGBA8888
#define FORMAT_RGBA8888 0
#endif
#ifndef FORMAT_RGBA8
#define FORMAT_RGBA8 0
#endif
#ifndef FORMAT_DXT5
#define FORMAT_DXT5 4
#endif
#ifndef FORMAT_DXT3
#define FORMAT_DXT3 6
#endif
#ifndef FORMAT_DXT1
#define FORMAT_DXT1 7
#endif
#ifndef FORMAT_RG88
#define FORMAT_RG88 8
#endif
#ifndef FORMAT_R8
#define FORMAT_R8 9
#endif

#ifndef TEX0FORMAT
#define TEX0FORMAT FORMAT_RGBA8888
#endif

// An R8 sample carries one grayscale channel: the conversion returns
// the channel VALUE as a float (the R8 upload replicates the byte
// into every channel, so `sample.r` is the value; the height/mask
// data R8 textures hold is consumed through alpha by the caller).
float ConvertSampleR8(vec4 sample) {
    return sample.r;
}

// Reconstructs the z component of a tangent-space normal packed in the
// two channels of an RG88 texture (xy stored remapped to 0..1), leaving
// the stored channels' meaning untouched for non-normal data paths that
// only branch here on the RG88 id. The RG88 upload layout is
// (r, r, r, g): the second stored channel travels in `.a`, NOT `.g`
// (which duplicates `.r`) — reading `.g` as ny reconstructed every
// normal with ny == nx.
vec4 ConvertSampleRG88(vec4 sample) {
    vec2 xy = vec2(sample.r, sample.a) * 2.0 - 1.0;
    float z = sqrt(clamp(1.0 - dot(xy, xy), 0.0, 1.0));
    return vec4(sample.r, sample.a, z * 0.5 + 0.5, sample.a);
}

// Converts a `g_Texture0` sample for the texture's declared format.
vec4 ConvertTexture0Format(vec4 sample) {
#if TEX0FORMAT == FORMAT_R8
    return vec4(1.0, 1.0, 1.0, ConvertSampleR8(sample));
#elif TEX0FORMAT == FORMAT_RG88
    // Greyscale image with alpha (per WE docs): the RG88 upload layout
    // is (r, r, r, g) — the first stored channel replicated into rgb,
    // the second stored channel in alpha — so the conversion is that
    // swizzle, NOT a normal decompression (`ConvertSampleRG88` above
    // is the normal-map helper; non-normal RG88 data (masks/heights)
    // must pass through un-decompressed here).
    return vec4(sample.r, sample.r, sample.r, sample.a);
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
    // DXT5n-packed form (WE docs): the normal was compiled in DXT5n
    // format, where X is stored in the alpha channel and Y in the
    // green channel (the DXT5 alpha block and the 6-bit green channel
    // compress those two components at the highest precision; R/B are
    // blanked with Y). So the xy pair comes from `.ag`, NOT `.rg` —
    // reading `.r` reconstructed nx from the blanked Y copy.
    return DecompressNormal(vec3(compressed.a, compressed.g, compressed.b));
}

// `DecompressNormal` keeping a mask channel alongside the normal.
// Same DXT5n packing (X in `.a`, Y in `.g`), but the mask is carried
// in `.r` (the blanked-red slot) instead of the alpha — alpha already
// carries the normal X component here, so the coverage mask cannot
// ride in `.a` as it does for a plain RGBA normal.
vec4 DecompressNormalWithMask(vec4 compressed) {
    vec3 packed = DecompressNormal(vec3(compressed.a, compressed.g, compressed.b));
    return vec4(packed, compressed.r);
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
