// TruongPaper clean-room replacement for the Wallpaper Engine "common_vertex.h" include:
// vertex-stage shaders only need the shared helpers and casts from common.h.
#ifndef TP_COMMON_VERTEX_H
#define TP_COMMON_VERTEX_H
#include "common.h"

// Builds an orthonormal tangent-space basis (columns: tangent, bitangent,
// normal) from a normal and a tangent: the tangent is re-orthogonalised
// against the normal (Gram-Schmidt) so a skewed authored tangent cannot
// shear the basis, and the bitangent follows the right-handed convention.
mat3 BuildTangentSpace(vec3 normal, vec3 tangent) {
    vec3 n = dot(normal, normal) > 1e-12 ? normalize(normal) : vec3(0.0, 0.0, 1.0);
    vec3 t = tangent - n * dot(n, tangent);
    if (dot(t, t) < 1e-8) {
        // Degenerate tangent (parallel to the normal): any perpendicular.
        vec3 helper = abs(n.y) < 0.999 ? vec3(0.0, 1.0, 0.0) : vec3(1.0, 0.0, 0.0);
        t = helper - n * dot(n, helper);
    }
    t = normalize(t);
    vec3 b = cross(n, t);
    return mat3(t, b, n);
}

// Tangent-with-sign overload: `tangent.w` carries the handedness of
// the authored frame (WE stores ±1 there): a negative w flips the
// bitangent column so a mirrored tangent frame stays mirrored
// (preserving the sign bitangent per WE).
mat3 BuildTangentSpace(vec3 normal, vec4 tangent) {
    mat3 basis = BuildTangentSpace(normal, tangent.xyz);
    if (tangent.w < 0.0) {
        basis[1] = -basis[1];
    }
    return basis;
}

// Model-space overload: the normal and tangent are first rotated by
// the given basis (callers pass the model rotation), then built as
// above with the tangent's sign bitangent preserved.
mat3 BuildTangentSpace(mat3 model, vec3 normal, vec4 tangent) {
    return BuildTangentSpace(model * normal, vec4(model * tangent.xyz, tangent.w));
}

// Full-basis overload: both authored axes are re-orthogonalised against
// the normal and each other, keeping the authored bitangent's side
// (a mirrored tangent frame flips the bitangent to match).
mat3 BuildTangentSpace(vec3 normal, vec3 tangent, vec3 bitangent) {
    vec3 n = dot(normal, normal) > 1e-12 ? normalize(normal) : vec3(0.0, 0.0, 1.0);
    vec3 t = tangent - n * dot(n, tangent);
    if (dot(t, t) < 1e-8) {
        vec3 helper = abs(n.y) < 0.999 ? vec3(0.0, 1.0, 0.0) : vec3(1.0, 0.0, 0.0);
        t = helper - n * dot(n, helper);
    }
    t = normalize(t);
    vec3 b = bitangent - n * dot(n, bitangent) - t * dot(t, bitangent);
    if (dot(b, b) < 1e-8) {
        b = cross(n, t);
    } else {
        // Keep the authored side: a deliberately mirrored tangent
        // frame (negative-determinant basis) stays mirrored.
        b = normalize(b);
    }
    return mat3(t, b, n);
}

// Normal-only overload: an arbitrary orthonormal pair around the normal
// (for tangent-space effects that derive tangents from UV derivatives).
mat3 BuildTangentSpace(vec3 normal) {
    vec3 n = dot(normal, normal) > 1e-12 ? normalize(normal) : vec3(0.0, 0.0, 1.0);
    vec3 helper = abs(n.y) < 0.999 ? vec3(0.0, 1.0, 0.0) : vec3(1.0, 0.0, 0.0);
    vec3 t = normalize(helper - n * dot(n, helper));
    return mat3(t, cross(n, t), n);
}

#endif
