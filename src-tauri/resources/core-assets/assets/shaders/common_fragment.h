// TruongPaper clean-room replacement for the Wallpaper Engine "common_fragment.h" include:
// small fragment-stage helpers shared by effects.
#ifndef TP_COMMON_FRAGMENT_H
#define TP_COMMON_FRAGMENT_H

// Perceptual luminance of a colour.
float tpLuminance(vec3 rgb) {
    return dot(rgb, vec3(0.2126, 0.7152, 0.0722));
}

// Maps a 0..1 value through a two-colour gradient.
vec3 tpGradient2(vec3 a, vec3 b, float t) {
    return mix(a, b, clamp(t, 0.0, 1.0));
}

#ifndef TP_DECOMPRESS_NORMAL
#define TP_DECOMPRESS_NORMAL
// Unpacks a tangent-space normal stored in a texture's red and green channels.
vec3 DecompressNormal(vec4 n) {
    vec2 xy = n.xy * 2.0 - 1.0;
    return vec3(xy, sqrt(max(0.0, 1.0 - dot(xy, xy))));
}
#endif

#endif
