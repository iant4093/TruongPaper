// Refracting sprite particles (the `REFRACT` combo of `genericparticle`).
// The colour texture is only a mask; the sprite shows the scene behind it, shifted by a
// normal map. Output alpha is the mask, so flat normals leave the scene unchanged.
struct SimpleUniforms {
    mvp: mat4x4<f32>,
    color: vec4<f32>,
};
struct RefractParams {
    amount: vec4<f32>,
    // Destination render-target size in pixels, written per draw: the
    // refraction offset is a UV fraction, and converting it with the
    // backdrop texture's dims (scene-sized) while adding it to
    // destination pixels over-bends whenever the destination is a
    // smaller group target (offset × backdrop/dest too large).
    dest_dims: vec2<f32>,
};
@group(0) @binding(0) var<uniform> u: SimpleUniforms;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var src_sampler: sampler;
@group(1) @binding(0) var normal_tex: texture_2d<f32>;
@group(1) @binding(1) var scene_backdrop: texture_2d<f32>;
@group(1) @binding(2) var<uniform> rp: RefractParams;

struct VsIn {
    @location(0) position: vec3<f32>,
    @location(1) texcoord_rot_size: vec4<f32>,
    @location(2) color: vec4<f32>,
    @location(3) velocity_life: vec4<f32>,
    @location(4) rotation_xy: vec2<f32>,
};
struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) rot: vec2<f32>,
};

@vertex
fn vs_main(v: VsIn) -> VsOut {
    let uv = v.texcoord_rot_size.xy;
    let half_size = v.texcoord_rot_size.w;
    let corner = vec2<f32>(uv.x - 0.5, 0.5 - uv.y) * 2.0 * half_size;
    let c = cos(v.texcoord_rot_size.z);
    let s = sin(v.texcoord_rot_size.z);
    let rotated = vec2<f32>(corner.x * c - corner.y * s, corner.x * s + corner.y * c);
    var out: VsOut;
    out.position = u.mvp * vec4<f32>(v.position + vec3<f32>(rotated, 0.0), 1.0);
    // `rotation_xy` carries the sampling uv (a sprite-sheet frame remaps
    // it), like the plain particle shader; `uv` only places the quad corner.
    out.uv = v.rotation_xy;
    // Clamp the vertex colour product (NaN -> 0) like the plain particle
    // shader: an overflowing/NaN product written into the varying
    // interpolated inf/NaN across the quad before the fragment stage ran.
    let product = v.color * u.color;
    let clamped = clamp(product, vec4<f32>(-65504.0), vec4<f32>(65504.0));
    // Pre-clamp NaN test: clamp(NaN) lowers to the low bound, never NaN.
    out.color = select(vec4<f32>(0.0), clamped, product == product);
    out.rot = vec2<f32>(c, s);
    return out;
}

fn refract_offset(n: vec2<f32>, amount: f32, strength: f32) -> vec2<f32> {
    // Clamp the amount BEFORE multiplying: a huge finite amount overflowed
    // the product to inf, and the 0.15 length-cap rescale then computed
    // inf * 0 = NaN. Capping first (then x normal x scale, then the 0.15
    // length cap) keeps every intermediate finite; the cap is far above
    // any amount that can reach the 0.15 saturation length on its own.
    let capped_amount = clamp(amount, -1.0e30, 1.0e30);
    var o = n * capped_amount * strength * 0.1;
    // Sanitise non-finite components (NaN -> 0, ±inf -> ±1e15 via the
    // clamp), then clamp to ±1e15 before any length work: squaring a
    // 1e29 component in `length(o)` overflowed f32 to inf, and the
    // 0.15 rescale then computed `o * 0` (or NaN for infinite `o`).
    o = select(vec2<f32>(0.0), o, o == o);
    o = clamp(o, vec2<f32>(-1.0e15), vec2<f32>(1.0e15));
    // Overflow-safe length via max-component normalisation: `o / m`
    // has components in [-1, 1], so its length cannot overflow, and
    // scaling back by `m` (≤ 1e15 after the clamp) stays finite.
    let m = max(abs(o.x), abs(o.y));
    let len = select(0.0, m * length(o / m), m > 0.0);
    return select(o, o * (0.15 / max(len, 1e-6)), len > 0.15);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let mask = textureSample(src_tex, src_sampler, in.uv);
    let strength = clamp(mask.a * mask.r * in.color.a, 0.0, 1.0);
    let n = textureSample(normal_tex, src_sampler, in.uv).xy * 2.0 - 1.0;
    // Normal maps are authored in sprite space (y up); the sprite is rotated, screen y is down.
    let nw = vec2<f32>(n.x * in.rot.x - n.y * in.rot.y, -(n.x * in.rot.y + n.y * in.rot.x));
    let dims = vec2<f32>(textureDimensions(scene_backdrop));
    let off = refract_offset(nw, rp.amount.x, strength);
    // `off` is a UV-space offset: in destination pixels it is
    // `off * backdrop_dims * (dest_dims / backdrop_dims)`, i.e.
    // `off * dest_dims`. The backdrop copy is made at the destination's
    // own texel scale (origin-aligned), so destination pixel
    // coordinates index it directly; only the offset magnitude needs
    // the dest/backdrop ratio.
    let dest_dims = max(rp.dest_dims, vec2<f32>(1.0));
    // Clamp to the smaller of backdrop/dest dims: a smaller group dest
    // must not sample stale scratch past its own edge in the backdrop.
    let lim = max(min(dims, dest_dims) - vec2<f32>(1.0), vec2<f32>(0.0));
    let pix = clamp(in.position.xy + off * dest_dims, vec2<f32>(0.0), lim);
    let scene = textureLoad(scene_backdrop, vec2<i32>(pix), 0);
    // Sanitise the backdrop: a non-finite HDR pixel (inf/NaN in the
    // half-float scene copy) must not pass through as the refracted
    // colour — clamp to ±32752 (the additive destination invariant's
    // half-range bound, so this write cannot leave the destination above
    // headroom for a following additive draw; see `blend_bounded_wgsl`),
    // NaN components to 0 (clamp alone propagates NaN, hence the select).
    let rgb_clamped = clamp(scene.rgb, vec3<f32>(-32752.0), vec3<f32>(32752.0));
    let rgb = select(vec3<f32>(0.0), rgb_clamped, scene.rgb == scene.rgb);
    return vec4<f32>(rgb, strength);
}
