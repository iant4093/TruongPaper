//! Wallpaper Engine GLSL shader preprocessor & `naga` transpiler.
//!
//! Deviations from the doc listing (all required to compile/run against the real crate set):
//! - `serde_json::Value` -> `crate::json::Value` (`serde_json` is not a dependency of this crate).
//! - `wgpu` 23 is built without the `naga-ir` feature, so `wgpu::ShaderSource::Naga` is not
//!   available. `compile_we_shader_pair` validates the `naga` modules and re-emits them as WGSL via
//!   `naga::back::wgsl` (the `wgsl-out` feature is enabled) before `create_shader_module`.
//!   The device-free half lives in [`translate_we_shader_pair`] so it can be tested headless.
//! - Combo `#define`s are emitted in sorted order (the doc iterated a `HashMap`, which made the
//!   output non-deterministic and therefore uncacheable).
//! - HLSL-style type aliases (`float2`, `float4`, ...) in loose uniforms are normalised to GLSL
//!   names when emitted into the std140 block, because the block is emitted *before* the preamble
//!   `#define float2 vec2` lines and would otherwise fail to parse.
//! - `naga::front::glsl` does not support combined `uniform sampler2D` declarations. Each
//!   `uniform sampler2D g_TextureN;` is emitted as `texture2D g_TextureN_WeTex` (set 1, binding N,
//!   same as the doc) plus `sampler g_TextureN_WeSmp` (set 1, binding N + 8) and a
//!   `#define g_TextureN sampler2D(g_TextureN_WeTex, g_TextureN_WeSmp)` so `texture(g_TextureN, uv)`
//!   call sites are unchanged.
//! - Loose-uniform de-duplication compared the bracketed array name against the bare name, so
//!   array uniforms declared in both stages were emitted twice; it now compares bare names.

use std::collections::{HashMap, HashSet};
use std::io::Result as IoResult;
use truongpaper_we_formats::binary::TexFormat;
use truongpaper_we_formats::vfs::WallpaperVfs;

use crate::json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeShaderStage {
    Vertex,
    Fragment,
}

const WE_GLSL_PREAMBLE: &str = r#"#version 330
precision highp float;
#define mul(x, y) ((y) * (x))
#define max(x, y) max(y, x)
#define lerp mix
#define frac fract
#define CAST2(x) (vec2(x))
#define CAST3(x) (vec3(x))
#define CAST4(x) (vec4(x))
#define CAST3X3(x) (mat3(x))
#define float1 float
#define float2 vec2
#define float3 vec3
#define float4 vec4
#define int1 int
#define int2 ivec2
#define int3 ivec3
#define int4 ivec4
#define uint1 uint
#define uint2 uvec2
#define uint3 uvec3
#define uint4 uvec4
#define bool1 bool
#define bool2 bvec2
#define bool3 bvec3
#define bool4 bvec4
#define saturate(x) (clamp(x, 0.0, 1.0))
#define texSample2D texture
#define texSample2DLod textureLod
#define log10(x) (log2(x) * 0.301029995663981)
#define atan2 atan
#define fmod(x, y) ((x)-(y)*trunc((x)/(y)))
#define ddx dFdx
#define ddy(x) dFdy(-(x))
#define GLSL 1
#define sample we_sample
"#;

const LIGHTING_V1_STUB: &str = r#"
vec3 PerformLighting_V1(vec3 worldPos, vec3 albedo, vec3 normal, vec3 viewDir,
    vec3 specularTint, vec3 baseReflectance, float roughness, float metallic) {
    return vec3(0.0);
}
"#;

/// Leading U+FEFF BOM is not whitespace to the text scanners and is
/// rejected by the GLSL parser downstream: strip it at shader entry
/// so first-line scans (combo comments, `#include`, declarations)
/// see the real first token.
fn strip_leading_bom(mut src: &str) -> &str {
    while let Some(rest) = src.strip_prefix('\u{FEFF}') {
        src = rest;
    }
    src
}

pub fn preprocess_we_shader(
    vfs: &WallpaperVfs,
    shader_virtual_path: &str,
    stage: WeShaderStage,
    pass_combos: &HashMap<String, i32>,
    tex0_format: Option<TexFormat>,
    bound_texture_slots: &[bool; 8],
) -> IoResult<String> {
    let raw_source = strip_leading_bom(&vfs.read_string(shader_virtual_path)?).to_string();
    let combos = shader_combos(
        &[&raw_source],
        pass_combos,
        tex0_format,
        bound_texture_slots,
    );
    prepare_shader_stage(vfs, &raw_source, stage, &combos)
}

pub fn preprocess_we_shader_pair(
    vfs: &WallpaperVfs,
    vertex_path: &str,
    fragment_path: &str,
    pass_combos: &HashMap<String, i32>,
    tex0_format: Option<TexFormat>,
    bound_texture_slots: &[bool; 8],
) -> IoResult<(String, String)> {
    let vertex = strip_leading_bom(&vfs.read_string(vertex_path)?).to_string();
    let fragment = strip_leading_bom(&vfs.read_string(fragment_path)?).to_string();
    let combos = shader_combos(
        &[&vertex, &fragment],
        pass_combos,
        tex0_format,
        bound_texture_slots,
    );
    Ok((
        prepare_shader_stage(vfs, &vertex, WeShaderStage::Vertex, &combos)?,
        prepare_shader_stage(vfs, &fragment, WeShaderStage::Fragment, &combos)?,
    ))
}

fn shader_combos(
    sources: &[&str],
    pass_combos: &HashMap<String, i32>,
    tex0_format: Option<TexFormat>,
    bound_texture_slots: &[bool; 8],
) -> HashMap<String, i32> {
    let mut combos = pass_combos.clone();

    // Rule 1: Automatic TEX0FORMAT injection for RG88 (8) and R8 (9)
    if let Some(fmt) = tex0_format {
        match fmt {
            TexFormat::RG88 => {
                combos.entry("TEX0FORMAT".into()).or_insert(8);
            }
            TexFormat::R8 => {
                combos.entry("TEX0FORMAT".into()).or_insert(9);
            }
            _ => {}
        }
    }

    // Parse // [COMBO] JSON lines & Rule 2: Sampler comment combo auto-activation.
    // Joined uniform lines: a wrapped grouped sampler declaration's
    // continuation declarators carry the combo comment too (on their
    // first or last physical line), which per-line scanning missed.
    for line in sources
        .iter()
        .flat_map(|source| joined_uniform_lines_with_comments(source).into_iter())
    {
        let line = line.as_str();
        let trimmed = line.trim();
        if let Some(json_str) = trimmed.strip_prefix("// [COMBO]") {
            if let Ok(val) = Value::parse(json_str.trim()) {
                if let (Some(name), Some(def)) = (
                    val.get("combo").and_then(|v| v.as_str()),
                    val.get("default").and_then(|v| v.as_i64()),
                ) {
                    combos.entry(name.to_string()).or_insert(def as i32);
                }
            }
        } else if let Some(declared) = {
            // Split at `;`: the trailing comment belongs to the last
            // statement on the line, so a same-line second sampler
            // (`uniform sampler2D a; uniform sampler2D g_Texture1; //
            // {combo}`) activates from it instead of never matching.
            let (code, _) = trimmed.split_once("//").unwrap_or((trimmed, ""));
            let last_segment = code
                .split([';', '}'])
                .filter(|s| !s.trim().is_empty())
                .last()
                .unwrap_or("");
            sampler2d_declarator_names(last_segment)
        } {
            if let Some((_, comment)) = trimmed.split_once("//") {
                // Exact-name match per declarator: a substring test made `g_Texture1`
                // match a grouped `g_Texture10` declaration (and vice versa).
                for name in &declared {
                    let name = name.as_str();
                    if let Some(digits) = name.strip_prefix("g_Texture") {
                        if let Ok(slot) = digits.parse::<usize>() {
                            if bound_texture_slots.get(slot).copied().unwrap_or(false) {
                                if let Some(val) = extract_comment_json_object(comment) {
                                    if let Some(combo_name) =
                                        val.get("combo").and_then(|v| v.as_str())
                                    {
                                        combos.entry(combo_name.to_string()).or_insert(1);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    combos
}

fn prepare_shader_stage(
    vfs: &WallpaperVfs,
    raw_source: &str,
    stage: WeShaderStage,
    combos: &HashMap<String, i32>,
) -> IoResult<String> {
    let raw_source = strip_leading_bom(raw_source);
    // Recursively expand #include "..." directives via 4-layer VFS
    let hoisted = hoist_sampler_declarations(raw_source);
    let expanded_body = crate::shader_compat::fixup_hlsl_source(&expand_includes(vfs, &hoisted)?);

    let mut out = String::with_capacity(expanded_body.len() + 2048);
    out.push_str(WE_GLSL_PREAMBLE);

    let mut sorted_combos: Vec<(&String, &i32)> = combos.iter().collect();
    sorted_combos.sort();
    for (k, v) in sorted_combos {
        // Combo names come from shader comments and pass data: anything that is not a
        // plain identifier would corrupt the `#define` line (or inject extra directives).
        if is_valid_define_name(k) {
            out.push_str(&format!("#define {k} {v}\n"));
        }
    }

    match stage {
        WeShaderStage::Vertex => {
            out.push_str("#define attribute in\n#define varying out\n");
        }
        WeShaderStage::Fragment => {
            out.push_str("#define varying in\nout vec4 out_FragColor;\n");
        }
    }

    // Rule 3: Replace #require LightingV1 and gl_FragColor -> out_FragColor.
    // The LightingV1 stub defines a function, so it may be emitted only
    // once per stage: a second `#require` (in the source or via an
    // included header) emitted a duplicate definition naga rejects.
    // Only a LIVE require latches the emission: a require inside a
    // `#if 0` (or otherwise provably inactive) branch, or inside a
    // comment, must not emit the stub there (the preprocessor would
    // drop it with the dead branch / it is not code at all) nor latch
    // the flag that suppresses a later live require's stub. Directive
    // and conditional tracking therefore runs on the whole-source
    // comment-masked twin (block-comment state carried across lines),
    // mirroring the 450 rewrite's activity tracking: unprovable
    // conditions stay active (the pre-existing behaviour).
    let masked_body = strip_comments(&expanded_body);
    let masked_lines: Vec<&str> = masked_body.lines().collect();
    let mut defined_macros: HashSet<String> = combos.keys().cloned().collect();
    // Seed with the defines already emitted above the body (the GLSL
    // preamble — `GLSL`, `mul`, `lerp`, `float2`, `texSample2D`, … —
    // and the per-stage `attribute`/`varying` defines): a body
    // `#ifdef GLSL` / `#if defined(GLSL)` is LIVE against the emitted
    // text, so seeding only the combos read it as inactive and
    // dropped its `#require LightingV1` stub (and mis-tracked every
    // dependent branch) for the rest of the stage.
    for line in WE_GLSL_PREAMBLE.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("#define ") {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                defined_macros.insert(name);
            }
        }
    }
    match stage {
        WeShaderStage::Vertex => {
            defined_macros.insert("attribute".to_string());
            defined_macros.insert("varying".to_string());
        }
        WeShaderStage::Fragment => {
            defined_macros.insert("varying".to_string());
        }
    }
    let mut seq_int_defines: HashMap<String, i64> =
        combos.iter().map(|(k, &v)| (k.clone(), v as i64)).collect();
    // `(parent_active, branch_active, branch_taken)` per `#if` level.
    let mut cond_frames: Vec<(bool, bool, bool)> = Vec::new();
    let mut lighting_v1_emitted = false;
    for (line_idx, line) in expanded_body.lines().enumerate() {
        let masked_line = masked_lines.get(line_idx).copied().unwrap_or(line);
        let masked_trimmed = masked_line.trim();
        let is_require = directive_rest(masked_trimmed, "require")
            .is_some_and(|rest| rest.split_whitespace().next() == Some("LightingV1"));
        // Conditional tracking on the masked line (a directive inside a
        // block/line comment is blanked there and never pushes/pops).
        if let Some(directive) = masked_trimmed.strip_prefix('#') {
            let directive = directive.trim_start();
            let kw_end = directive
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(directive.len());
            let kw = &directive[..kw_end];
            let arg = directive[kw_end..].trim();
            let parent_active = cond_frames.last().is_none_or(|f| f.0);
            let currently_active = cond_frames.iter().all(|f| f.1);
            match kw {
                "if" | "ifdef" | "ifndef" => {
                    let first_word = arg
                        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .next()
                        .unwrap_or("");
                    let cond = match kw {
                        "ifdef" => Some(defined_macros.contains(first_word)),
                        "ifndef" => Some(!defined_macros.contains(first_word)),
                        _ => simple_preproc_cond(arg, &defined_macros, &seq_int_defines),
                    };
                    let active = parent_active && cond.unwrap_or(true);
                    cond_frames.push((parent_active, active, active));
                }
                "elif" => {
                    if let Some(f) = cond_frames.last_mut() {
                        if !f.0 || f.2 {
                            f.1 = false;
                        } else {
                            f.1 = simple_preproc_cond(arg, &defined_macros, &seq_int_defines)
                                .unwrap_or(true);
                            f.2 = f.1;
                        }
                    }
                }
                "else" => {
                    if let Some(f) = cond_frames.last_mut() {
                        f.1 = f.0 && !f.2;
                        f.2 = true;
                    }
                }
                "endif" => {
                    cond_frames.pop();
                }
                "define" => {
                    if currently_active {
                        let name = arg
                            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                            .next()
                            .unwrap_or("");
                        if !name.is_empty() {
                            defined_macros.insert(name.to_string());
                            let rest = arg[name.len()..].trim_start();
                            let function_like = arg.as_bytes().get(name.len()) == Some(&b'(');
                            let value = if function_like {
                                None
                            } else {
                                let expr = split_real_line_comment(rest, false).0.trim();
                                // Signed map directly: a chained define
                                // through a negative (`#define A -2`,
                                // `#define B -A`) keeps its sign instead
                                // of dropping negative entries.
                                eval_int_expr(expr, &seq_int_defines)
                            };
                            match value {
                                Some(v) => {
                                    seq_int_defines.insert(name.to_string(), v);
                                }
                                None => {
                                    seq_int_defines.remove(name);
                                }
                            }
                        }
                    }
                }
                "undef" => {
                    if currently_active {
                        let name = arg
                            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                            .next()
                            .unwrap_or("");
                        if !name.is_empty() {
                            defined_macros.remove(name);
                            seq_int_defines.remove(name);
                        }
                    }
                }
                _ => {}
            }
        }
        if is_require {
            // Live requires emit (once); dead requires are dropped with
            // the branch/comment they sat in and never latch the flag,
            // so a later live require still emits its stub.
            let live = cond_frames.iter().all(|f| f.1);
            if live && !lighting_v1_emitted {
                lighting_v1_emitted = true;
                out.push_str(LIGHTING_V1_STUB);
                out.push('\n');
            }
        } else if stage == WeShaderStage::Fragment {
            out.push_str(&line.replace("gl_FragColor", "out_FragColor"));
            out.push('\n');
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }

    Ok(out)
}

/// Moves the unconditional `uniform sampler2D` declarations of a shader above its first
/// `#include`. Include headers (e.g. the blur helpers) sample `g_Texture0` themselves, but stock
/// shaders declare their samplers after the `#include` line, which GLSL would reject.
fn hoist_sampler_declarations(source: &str) -> String {
    // Whole-source masked view (block comments blanked with state
    // carried across lines, `//` tails blanked too): per-line stripping
    // hoisted samplers that sat on continuation lines of a multi-line
    // `/* … */` (commented declarations duplicated into the hoisted
    // block) and missed block-comment-led ones.
    let masked_src = strip_comments(source);
    let masked_lines: Vec<&str> = masked_src.lines().collect();
    if !masked_lines
        .iter()
        .any(|l| directive_rest(l.trim(), "include").is_some())
    {
        return source.to_string();
    }
    let mut depth = 0i32;
    let (mut hoisted, mut rest) = (String::new(), String::new());
    let lines: Vec<&str> = source.lines().collect();
    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        let masked_line = masked_lines.get(idx).copied().unwrap_or(line);
        let t = masked_line.trim();
        if matches!(directive_keyword(t), Some("if" | "ifdef" | "ifndef")) {
            depth += 1;
        } else if directive_keyword(t) == Some("endif") {
            depth -= 1;
        }
        // Masked starter test: a block-comment-led declaration
        // (`/*c*/ uniform sampler2D …`) read `/*c*/` as the first token
        // under the `//`-only strip and never hoisted; a declaration on
        // a continuation line of a multi-line block comment is blanked
        // in the whole-source mask and never hoists.
        let code = t;
        let masked_code = code;
        // A wrapped sampler declaration (`uniform sampler2D\n g_Texture0;`
        // or split after a comma) hoists as one block: moving only its
        // first physical line above the `#include` let the include
        // expansion land mid-declaration. The starter test accepts a
        // sampler type with no declarators yet on the first line.
        let is_sampler_start = depth == 0
            && (uniform_decl_rest(masked_code).is_some_and(|rest| {
                let ty = rest.split_whitespace().next().unwrap_or("");
                (ty.starts_with("sampler") && ty != "sampler")
                    || ty.starts_with("isampler")
                    || ty.starts_with("usampler")
            })
            // Bare `uniform` starter (`uniform\nsampler2D …`): the keyword
            // needs trailing whitespace `decl_keyword_rest` cannot see on
            // the lone-keyword line, so probe with a trailing space — a
            // rest that is then empty is the newline-split starter the
            // block join below completes (like `joined_uniform_lines`).
            || uniform_decl_rest(&format!("{masked_code} "))
                .is_some_and(|rest| rest.trim().is_empty()));
        if is_sampler_start && !masked_code.contains(';') {
            let mut block: Vec<&str> = vec![line];
            // Joined validation text from the whole-source mask: a
            // continuation inside a multi-line block comment contributes
            // no code (and no `;`), exactly as in the starter test.
            let mut joined_code = code.to_string();
            let mut j = idx + 1;
            // Directive-wrapped grouped declarations resume: a `#…`
            // line between wrapped declarators (`uniform sampler2D
            // g_A,\n#if X\n g_B,\n#else\n g_C,\n#endif\n g_D;`) is
            // carried inside the hoisted block (in order, so the
            // branches still wrap their declarators) and joining
            // continues after it. The block ends at the terminating
            // `;` seen at the relative conditional depth the block
            // started at (a `;` inside a branch does not end it);
            // `#include`/`#version` still break (moving them would
            // reorder the include expansion itself).
            let mut cond_depth = 0i32;
            while j < lines.len() {
                let cont = lines[j];
                let cont_masked = masked_lines.get(j).copied().unwrap_or(cont);
                if cont_masked.trim().starts_with('#') {
                    let kw = directive_keyword(cont_masked.trim());
                    if matches!(kw, Some("include" | "version")) {
                        break;
                    }
                    match kw {
                        Some("if" | "ifdef" | "ifndef") => cond_depth += 1,
                        Some("endif") => {
                            if cond_depth > 0 {
                                cond_depth -= 1;
                            }
                        }
                        _ => {}
                    }
                    block.push(cont);
                    j += 1;
                    if cond_depth == 0 && joined_code.contains(';') {
                        break;
                    }
                    continue;
                }
                joined_code.push(' ');
                joined_code.push_str(cont_masked.trim());
                block.push(cont);
                j += 1;
                if cond_depth == 0 && joined_code.contains(';') {
                    break;
                }
            }
            let target = if depth == 0 && sampler2d_declarator_names(&joined_code).is_some() {
                &mut hoisted
            } else {
                &mut rest
            };
            for bl in block {
                target.push_str(bl);
                target.push('\n');
            }
            idx = j;
            continue;
        }
        // Sampler after a same-line statement (`float g; uniform
        // sampler2D g_Texture0;`, `void m(){} uniform sampler2D …`): the
        // whole-line parse misses it, so hoist only the sampler
        // segment(s) and leave the preceding statement(s) in place.
        // The chunk branch must ALSO run when a first sampler terminates
        // on the line and a later one wraps (`uniform sampler2D g_A;
        // uniform sampler2D g_B,\n g_C;`): the whole-line declarator scan
        // returns names across the `;` boundary there, so an `is_none`
        // gate alone made this branch unreachable and the continuation
        // line fell to `rest` (severed at the `#include`). A mid-line
        // `;`/`}` with code after it is the chunk signal either way.
        let has_midline_boundary = masked_line.char_indices().any(|(i, c)| {
            (c == ';' || c == '}') && !masked_line[i + c.len_utf8()..].trim().is_empty()
        });
        if depth == 0 && (has_midline_boundary || sampler2d_declarator_names(masked_line).is_none())
        {
            // Chunk boundaries from the masked line (separators inside
            // comments/strings are blanked there), sliced from the raw
            // line at the same byte offsets (the mask is byte-preserving):
            // a `;` inside a block comment must not split (or hoist) a
            // commented sampler segment.
            let mut chunks: Vec<(&str, &str)> = Vec::new();
            let mut chunk_start = 0usize;
            for (i, c) in masked_line.char_indices() {
                if c == ';' || c == '}' {
                    chunks.push((&line[chunk_start..=i], masked_line[chunk_start..=i].trim()));
                    chunk_start = i + c.len_utf8();
                }
            }
            if chunk_start < line.len() {
                chunks.push((&line[chunk_start..], masked_line[chunk_start..].trim()));
            }
            let mut any_sampler = false;
            let mut last_hoisted = false;
            let mut rendered: Vec<(bool, &str)> = Vec::new();
            for (chunk, chunk_code) in &chunks {
                let chunk_code = *chunk_code;
                let is_sampler = sampler2d_declarator_names(chunk_code).is_some();
                let comment_only = chunk_code.is_empty();
                let hoist = is_sampler || (comment_only && last_hoisted);
                if is_sampler {
                    any_sampler = true;
                    last_hoisted = true;
                } else if !comment_only {
                    last_hoisted = false;
                }
                rendered.push((hoist, *chunk));
            }
            if any_sampler {
                // A wrapped same-line sampler (`float g; uniform
                // sampler2D g_A,\n g_B;`) hoists with its continuation
                // lines: the hoisted chunk has no terminating `;` on
                // this line, so join following lines (directive lines
                // carried in order, termination at conditional depth
                // 0, like the wrapped-declaration branch above) into
                // the hoisted block instead of severing the declarator
                // list at the `#include`.
                // LAST hoisted chunk only: an earlier terminated hoisted
                // sampler (`uniform sampler2D g_A;`) followed by an
                // unterminated wrapped one (`uniform sampler2D g_B,`)
                // still needs its continuation lines hoisted — the old
                // `.all()` read the terminated first chunk as "done"
                // and severed the wrapped declarator list at the
                // `#include`.
                // Trailing comment-only/empty chunks (hoisted only by
                // propagation from the last sampler) carry no `;` and
                // must not decide termination: the last MEANINGFUL
                // hoisted chunk does, or a sampler followed by a
                // trailing comment read as unterminated and swallowed
                // the following lines into the hoisted block.
                let hoisted_unterminated = rendered
                    .iter()
                    .rev()
                    .find(|(hoist, chunk)| *hoist && !strip_comments(chunk).trim().is_empty())
                    .is_some_and(|(_, chunk)| !strip_comments(chunk).contains(';'));
                let mut joined_code: String = rendered
                    .iter()
                    .filter(|(hoist, _)| *hoist)
                    .map(|(_, chunk)| strip_comments(chunk))
                    .collect();
                for (hoist, chunk) in &rendered {
                    let target = if *hoist { &mut hoisted } else { &mut rest };
                    target.push_str(chunk.trim_start());
                    target.push('\n');
                }
                if hoisted_unterminated {
                    let mut cond_depth = 0i32;
                    let mut j = idx + 1;
                    while j < lines.len() {
                        let cont = lines[j];
                        let cont_masked = masked_lines.get(j).copied().unwrap_or(cont);
                        if cont_masked.trim().starts_with('#') {
                            let kw = directive_keyword(cont_masked.trim());
                            if matches!(kw, Some("include" | "version")) {
                                break;
                            }
                            match kw {
                                Some("if" | "ifdef" | "ifndef") => cond_depth += 1,
                                Some("endif") => {
                                    if cond_depth > 0 {
                                        cond_depth -= 1;
                                    }
                                }
                                _ => {}
                            }
                            hoisted.push_str(cont);
                            hoisted.push('\n');
                            j += 1;
                            if cond_depth == 0 && joined_code.contains(';') {
                                break;
                            }
                            continue;
                        }
                        joined_code.push(' ');
                        joined_code.push_str(cont_masked.trim());
                        hoisted.push_str(cont);
                        hoisted.push('\n');
                        j += 1;
                        if cond_depth == 0 && joined_code.contains(';') {
                            break;
                        }
                    }
                    idx = j;
                } else {
                    idx += 1;
                }
                continue;
            }
        }
        // Whitespace-flexible via the shared sampler parser: a tab-aligned
        // or multi-space `uniform\tsampler2D …` must hoist exactly like the
        // single-space spelling (the old literal prefix missed it).
        let target = if depth == 0 && sampler2d_declarator_names(masked_line).is_some() {
            &mut hoisted
        } else {
            &mut rest
        };
        target.push_str(line);
        target.push('\n');
        idx += 1;
    }
    hoisted.push_str(&rest);
    hoisted
}

/// Largest shader source after `#include` expansion. Real shaders stay far below; a header that
/// includes itself several times would otherwise grow exponentially until memory runs out.
const MAX_EXPANDED_SHADER_BYTES: usize = 4 * 1024 * 1024;

/// Expands `#include`s. An include already being expanded (a cycle) is dropped, and the
/// result is capped at [`MAX_EXPANDED_SHADER_BYTES`].
fn expand_includes(vfs: &WallpaperVfs, source: &str) -> IoResult<String> {
    let mut stack = Vec::new();
    let mut result = String::with_capacity(source.len());
    // Memoised expanded include contents per path: diamond include
    // graphs (`a` and `b` both include `d`, which includes further
    // headers) otherwise re-read and re-expand `d`'s whole subtree at
    // every occurrence — exponential VFS reads on a chain of diamonds
    // that stays under the output cap. The ancestor-cycle stack is
    // still consulted before a hit (a path currently being expanded is
    // skipped, as before), and the output cap still applies to the
    // expanded text a hit inserts.
    let mut memo: std::collections::HashMap<(String, String), String> =
        std::collections::HashMap::new();
    expand_includes_recursive(vfs, source, 0, &mut stack, &mut result, &mut memo)?;
    Ok(result)
}

/// The path token of an `#include` directive: "..." or <...> quoted, else the first
/// whitespace-delimited token (so a trailing `// comment` is not glued onto the path).
fn parse_include_path(rest: &str) -> Option<&str> {
    let rest = rest.trim();
    if let Some(q) = rest.strip_prefix('"') {
        q.split('"').next().filter(|s| !s.is_empty())
    } else if let Some(a) = rest.strip_prefix('<') {
        a.split('>').next().filter(|s| !s.is_empty())
    } else {
        rest.split_whitespace()
            .next()
            .filter(|s| !s.is_empty() && !s.starts_with("//"))
    }
}

fn expand_includes_recursive(
    vfs: &WallpaperVfs,
    source: &str,
    depth: usize,
    stack: &mut Vec<String>,
    result: &mut String,
    memo: &mut std::collections::HashMap<(String, String), String>,
) -> IoResult<()> {
    // A BOM at the head of an included file is the same non-token
    // downstream as at a stage entry: strip it before scanning its
    // first line for directives.
    let source = strip_leading_bom(source);
    if depth > 16 {
        // A deeper chain is a cycle/runaway include, not more source: pushing the raw text
        // would both blow past the size cap and leave its `#include`s unexpanded.
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "shader #include nesting exceeds 16 levels",
        ));
    }
    // Comment-masked twin (whole-source block-comment state, byte/line
    // aligned): an `#include` inside a (possibly multi-line) block
    // comment is comment text, not a directive — expanding it spliced
    // the included file into the shader at a comment position (and a
    // second expansion of the same commented include re-read it).
    // Detection/parsing runs on the masked line; the ORIGINAL line is
    // what gets emitted for non-includes.
    let masked_source = strip_comments(source);
    for (line, masked_line) in source.lines().zip(masked_source.lines()) {
        if result.len() > MAX_EXPANDED_SHADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "shader is too large after #include expansion",
            ));
        }
        let trimmed = masked_line.trim();
        if let Some(rest) = directive_rest(trimmed, "include") {
            // Parse the quoted token itself: trimming quotes from the whole remainder glued a
            // trailing comment (or a second token) onto the path and the include never resolved.
            let inc_path = parse_include_path(rest).unwrap_or_default();
            let full_inc = if inc_path.starts_with("shaders/") {
                inc_path.to_string()
            } else {
                format!("shaders/{inc_path}")
            };
            if stack.contains(&full_inc) {
                // Already being expanded: a cycle.
                continue;
            }
            // Memo keyed by ancestor stack too: an expansion computed
            // under one ancestor chain skips cycle targets another
            // chain would expand (and vice versa), so a path-only hit
            // spliced the wrong subtree in under a different stack.
            let memo_key = (full_inc.clone(), stack.join("\u{1f}"));
            if let Some(cached) = memo.get(&memo_key) {
                // Diamond reuse: insert the memoised expansion without
                // re-reading/re-expanding the subtree. The depth and
                // output caps apply exactly as on the cold path.
                if depth + 1 > 16 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "shader #include nesting exceeds 16 levels",
                    ));
                }
                result.push_str(cached);
                result.push('\n');
                if result.len() > MAX_EXPANDED_SHADER_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "shader is too large after #include expansion",
                    ));
                }
                continue;
            }
            if let Ok(inc_content) = vfs.read_string(&full_inc) {
                stack.push(full_inc.clone());
                let mut expanded = String::new();
                let expanded_result = expand_includes_recursive(
                    vfs,
                    &inc_content,
                    depth + 1,
                    stack,
                    &mut expanded,
                    memo,
                );
                stack.pop();
                expanded_result?;
                // Retain the expansion for later occurrences, bounded
                // by the same total budget as the output cap.
                let memo_total: usize = memo.values().map(|v| v.len()).sum();
                if memo_total.saturating_add(expanded.len()) <= MAX_EXPANDED_SHADER_BYTES {
                    memo.insert(memo_key, expanded.clone());
                }
                result.push_str(&expanded);
                // Same post-append cap as the memoised path: an include
                // at EOF (no following line to trip the loop-top check)
                // otherwise returned several times the cap.
                result.push('\n');
                if result.len() > MAX_EXPANDED_SHADER_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "shader is too large after #include expansion",
                    ));
                }
                continue;
            }
        }
        result.push_str(line);
        result.push('\n');
        // Post-append cap for ordinary lines too: the loop-top check
        // only trips before the NEXT line, so an oversized final line
        // otherwise returned Ok past `MAX_EXPANDED_SHADER_BYTES`.
        if result.len() > MAX_EXPANDED_SHADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "shader is too large after #include expansion",
            ));
        }
    }
    Ok(())
}

/// Whitespace-flexible `varying`/`in`/`out vecN <declarators>` parse shared by the
/// linked-varying and texcoord detectors: shader sources in the wild align
/// declarations with tabs or runs of spaces (`varying\tvec4  v_X;`), which the
/// old literal single-space prefixes missed entirely. Returns
/// `(kind, width, declarators)` with declarators as the remaining text.
fn parse_varying_decl(core: &str) -> Option<(&str, usize, &str)> {
    // Tokenise the comment-masked twin (`strip_comments` preserves byte
    // length, so offsets index `core` directly): a block/line comment in
    // ANY position — leading (`/*c*/ varying …`), between the storage
    // qualifier and the type (`varying /*c*/ vec4 …`), between qualifiers,
    // or between the type and the declarators (`vec4 /*c*/ v_X;`) — is a
    // token separator, and previously read as the token itself at every
    // position the leading-comment strip did not cover.
    let masked = strip_comments(core);
    fn take_token(masked: &str, mut pos: usize) -> Option<(usize, usize, usize)> {
        let bytes = masked.as_bytes();
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let start = pos;
        while pos < bytes.len() && !bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        (pos > start).then_some((start, pos, pos))
    }
    fn skip_layout_at(masked: &str, pos: usize) -> usize {
        // The preprocessor's `skip_layout_prefix` returns the text after
        // any balanced `layout(…)` prefixes (trimmed when there is none).
        let after = skip_layout_prefix(&masked[pos..]);
        masked.len() - after.len()
    }
    let is_qualifier = |tok: &str| {
        matches!(
            tok,
            "highp"
                | "mediump"
                | "lowp"
                | "flat"
                | "smooth"
                | "centroid"
                | "noperspective"
                | "sample"
                | "invariant"
        )
    };
    // A balanced `layout(…)` prefix may lead the declaration
    // (`layout(location = 0) varying vec4 …`) or sit between the storage
    // qualifier and the type: skip it like `uniform_decl_rest` does.
    let (mut tok_s, mut tok_e, mut next) = take_token(&masked, skip_layout_at(&masked, 0))?;
    // Precision/interpolation qualifiers may precede the storage qualifier
    // (`highp varying vec4 …`, `flat varying vec4 …`, `flat highp out vec4 …`)
    // and sit between it and the type (`varying highp vec4 …`,
    // `varying flat vec4 …`); skip any run in either position.
    while is_qualifier(&masked[tok_s..tok_e]) {
        let (k_s, k_e, k_n) = take_token(&masked, skip_layout_at(&masked, next))?;
        tok_s = k_s;
        tok_e = k_e;
        next = k_n;
    }
    let kind = &core[tok_s..tok_e];
    if !matches!(kind, "varying" | "in" | "out") {
        return None;
    }
    let (mut tok_s, mut tok_e, mut next2) = take_token(&masked, skip_layout_at(&masked, next))?;
    while is_qualifier(&masked[tok_s..tok_e]) {
        let (k_s, k_e, k_n) = take_token(&masked, skip_layout_at(&masked, next2))?;
        tok_s = k_s;
        tok_e = k_e;
        next2 = k_n;
    }
    let ty = &masked[tok_s..tok_e];
    let width = match ty {
        "float" | "int" | "uint" | "bool" | "float1" | "int1" | "uint1" | "bool1" => 1,
        "vec2" | "float2" | "ivec2" | "uvec2" | "bvec2" => 2,
        "vec3" | "float3" | "ivec3" | "uvec3" | "bvec3" => 3,
        "vec4" | "float4" | "ivec4" | "uvec4" | "bvec4" => 4,
        _ => return None,
    };
    // Declarators start at the first masked non-whitespace after the type
    // (skipping any comment between the type and the first declarator).
    let mut rest_start = next2;
    let mbytes = masked.as_bytes();
    while rest_start < mbytes.len() && mbytes[rest_start].is_ascii_whitespace() {
        rest_start += 1;
    }
    Some((kind, width, &core[rest_start..]))
}

/// `(code, real // comment)` split for one physical line, block-comment
/// aware: a `//` inside a `/* … */` span (including one carried over
/// from earlier lines via `starts_in_block`) is block-comment text, not
/// a line comment — the naive `split("//")` truncated code after such a
/// `//` (`varying vec2 a, /* // */ b`) and salvaged the block tail as a
/// fake line comment. String literals are honoured too.
fn split_real_line_comment(line: &str, starts_in_block: bool) -> (&str, Option<&str>) {
    let bytes = line.as_bytes();
    let (mut i, mut in_block, mut in_string) = (0usize, starts_in_block, false);
    while i < bytes.len() {
        let b = bytes[i];
        if in_block {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_string {
            match b {
                b'\\' => i += 2,
                b'"' => {
                    in_string = false;
                    i += 1;
                }
                _ => i += 1,
            }
            continue;
        }
        match b {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                return (&line[..i], Some(&line[i + 2..]));
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                in_block = true;
                i += 2;
            }
            b'"' => {
                in_string = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    (line, None)
}

/// Block-comment state at byte offset `at` within one line started
/// with `starts_in_block` (string-aware, mirroring
/// [`split_real_line_comment`]): used to carry the correct state
/// onto a synthesized suffix line re-entering a scan.
fn block_comment_state_at(text: &str, at: usize, starts_in_block: bool) -> bool {
    let bytes = text.as_bytes();
    let (mut i, mut in_block, mut in_string) = (0usize, starts_in_block, false);
    while i < at.min(bytes.len()) {
        let b = bytes[i];
        if in_block {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_string {
            match b {
                b'\\' => i += 2,
                b'"' => {
                    in_string = false;
                    i += 1;
                }
                _ => i += 1,
            }
            continue;
        }
        match b {
            b'/' if bytes.get(i + 1) == Some(&b'/') => break,
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                in_block = true;
                i += 2;
            }
            b'"' => {
                in_string = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    in_block
}

/// Whether each physical line of `src` starts inside a `/* … */`
/// block comment (state carried across lines, string-aware per line —
/// the same convention the 450 rewrite's per-line mask uses).
fn line_block_comment_starts(src: &str) -> Vec<bool> {
    let mut starts = Vec::new();
    let (mut in_block, mut in_string) = (false, false);
    for line in src.lines() {
        starts.push(in_block);
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if in_block {
                if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    in_block = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_string {
                match b {
                    b'\\' => i += 2,
                    b'"' => {
                        in_string = false;
                        i += 1;
                    }
                    _ => i += 1,
                }
                continue;
            }
            match b {
                b'/' if bytes.get(i + 1) == Some(&b'/') => break,
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    in_block = true;
                    i += 2;
                }
                b'"' => {
                    in_string = true;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        in_string = false;
    }
    starts
}

/// Physical lines with wrapped `varying`/`in` declarations joined onto
/// one logical line (comments carried to the end, like
/// `joined_uniform_lines_with_comments`): a declaration split after a
/// comma (`varying vec4 v_A,\n v_B;`) or after its type/keyword reads
/// as one declarator list, so continuation declarators are neither
/// missed by the scans nor orphaned as bare `v_B;` lines by rewrites.
fn joined_varying_decl_lines(src: &str) -> Vec<String> {
    fn is_starter_segment(seg: &str) -> bool {
        let seg = seg.trim();
        if parse_varying_decl(seg).is_some() {
            return true;
        }
        // Split after the keyword/qualifiers only (`varying\n vec2 …`).
        // Masked: a comment-led keyword run (`/*c*/ varying`) reads the
        // comment as its first token on the raw text.
        !seg.is_empty()
            && strip_comments(seg).split_whitespace().all(|tok| {
                matches!(
                    tok,
                    "varying"
                        | "in"
                        | "out"
                        | "highp"
                        | "mediump"
                        | "lowp"
                        | "flat"
                        | "smooth"
                        | "centroid"
                        | "noperspective"
                        | "sample"
                        | "invariant"
                )
            })
    }
    let lines: Vec<&str> = src.lines().collect();
    // Comment-masked twin (aligned 1:1) for directive detection while
    // joining: a `#…` inside a block comment is not a directive break.
    let masked_src = strip_comments(src);
    let masked_lines: Vec<&str> = masked_src.lines().collect();
    // Block-comment start state per physical line (aligned 1:1): the
    // real-`//` split below must not treat a `//` inside a carried-over
    // `/* … */` span as a line comment.
    let line_starts_in_block = line_block_comment_starts(src);
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let first = lines[i];
        let (first_code_full, first_line_comment) =
            split_real_line_comment(first, line_starts_in_block.get(i).copied().unwrap_or(false));
        let first_code = first_code_full.trim();
        // A wrapped declaration is the statement-boundary TAIL segment
        // reaching end-of-line unterminated: a same-line preceding
        // statement (`float g; varying vec2 a,`) terminates at its own
        // `;`, so a whole-line `contains(';')` test suppressed joining
        // and orphaned the continuation declarator. Join until a `;`
        // appears after the tail segment's start instead.
        // Masked search (offsets align 1:1): a `;`/`{`/`}` inside a
        // block comment in the tail is comment text, not a statement
        // boundary, and must not end/start the tail segment. The
        // whole-source masked twin carries carried-over block state, so
        // the search runs on it (not a per-line strip that starts
        // outside every block comment).
        let indent_len = first.len() - first.trim_start().len();
        let masked_first = masked_lines.get(i).copied().unwrap_or(first);
        let tail_start = masked_first[..(indent_len + first_code.len()).min(masked_first.len())]
            .rfind([';', '{', '}'])
            .map_or(0, |at| at + 1)
            .saturating_sub(indent_len)
            .min(first_code.len());
        let tail = &first_code[tail_start..];
        if is_starter_segment(tail) {
            let indent_len = first.len() - first.trim_start().len();
            let acc = format!("{}{}", &first[..indent_len], first_code);
            let decl_start = indent_len + tail_start;
            let mut comments: Vec<&str> = Vec::new();
            if let Some(c) = first_line_comment {
                if !c.trim().is_empty() {
                    comments.push(c.trim());
                }
            }
            let mut j = i + 1;
            // Directive break+resume with conditional collection, like
            // `joined_uniform_lines`: a `#…` line never folds into the
            // declarator list. Non-conditional directives at depth 0
            // defer and joining resumes on the same logical line;
            // conditional directives break segments, and branch /
            // post-`#endif` declarators resume with the type prefix as
            // separate logical lines (instead of orphaning them bare).
            let mut segments: Vec<(String, bool)> = Vec::new();
            let mut deferred: Vec<String> = Vec::new();
            let mut cur: Option<String> = Some(acc);
            let mut cur_decl_start = decl_start;
            let mut resume_prefix: Option<String> = None;
            let mut cond_depth = 0i32;
            let mut await_resume = true;
            loop {
                if let Some(c) = &cur {
                    // Masked terminator search: a `;` inside a block
                    // comment accumulated into the declaration does not
                    // terminate it.
                    if strip_comments(&c[cur_decl_start..]).contains(';') {
                        if cond_depth == 0 {
                            break;
                        }
                        segments.push((cur.take().unwrap(), true));
                        await_resume = false;
                        continue;
                    }
                }
                if j >= lines.len() {
                    break;
                }
                let cont_masked = masked_lines.get(j).copied().unwrap_or(lines[j]);
                if cont_masked.trim().starts_with('#') {
                    let kw = directive_keyword(cont_masked.trim());
                    let depth_before = cond_depth;
                    let segment_break = depth_before > 0
                        || matches!(kw, Some("if" | "ifdef" | "ifndef" | "elif" | "else"));
                    if cur.is_some() && segment_break {
                        let emitted = cur.take().unwrap();
                        if resume_prefix.is_none() {
                            let full = resumed_decl_prefix(&strip_comments(&emitted))
                                .unwrap_or_else(|| strip_comments(&emitted));
                            let seg_start = full.rfind([';', '}']).map_or(0, |at| at + 1);
                            resume_prefix = Some(full[seg_start..].to_string());
                        }
                        segments.push((emitted, true));
                        segments.push((lines[j].to_string(), false));
                        await_resume = true;
                    } else if cur.is_some() {
                        deferred.push(lines[j].to_string());
                    } else {
                        segments.push((lines[j].to_string(), false));
                    }
                    match kw {
                        Some("if" | "ifdef" | "ifndef") => cond_depth += 1,
                        Some("endif") => {
                            if cond_depth > 0 {
                                cond_depth -= 1;
                            }
                        }
                        _ => {}
                    }
                    if cur.is_none()
                        && (matches!(kw, Some("elif" | "else"))
                            || (kw == Some("endif") && cond_depth == 0))
                    {
                        await_resume = true;
                    }
                    j += 1;
                    continue;
                }
                let cont = lines[j];
                let (cont_code_full, cont_line_comment) = split_real_line_comment(
                    cont,
                    line_starts_in_block.get(j).copied().unwrap_or(false),
                );
                let cont_code = cont_code_full.trim();
                match &mut cur {
                    Some(c) => {
                        c.push(' ');
                        c.push_str(cont_code);
                        if let Some(cm) = cont_line_comment {
                            if !cm.trim().is_empty() {
                                comments.push(cm.trim());
                            }
                        }
                    }
                    None => {
                        if await_resume {
                            let prefix = resume_prefix.clone().unwrap_or_default();
                            cur = Some(format!("{prefix}{cont_code}"));
                            cur_decl_start = 0;
                            if let Some(cm) = cont_line_comment {
                                if !cm.trim().is_empty() {
                                    comments.push(cm.trim());
                                }
                            }
                        } else {
                            segments.push((lines[j].to_string(), false));
                        }
                    }
                }
                j += 1;
            }
            if let Some(c) = cur {
                segments.push((c, true));
            }
            for (segment, is_decl) in segments {
                if is_decl && !comments.is_empty() {
                    out.push(format!("{segment} // {}", comments.join(" ")));
                } else {
                    out.push(segment);
                }
            }
            out.extend(deferred);
            i = j;
        } else {
            out.push(first.to_string());
            i += 1;
        }
    }
    out
}

/// Rule 4: Upgrades a vertex varying to the fragment shader's wider
/// declared width (`vec2`→`vec4`, `vec3`→`vec4`, `vec2`→`vec3`, …)
/// whenever the fragment declares the same name wider, and wraps bare
/// assignments `<name> = <rhs>;` into the target-width constructor
/// (`vec4(<rhs>, 0.0, 1.0)`, `vec3(<rhs>, 1.0)`, …).
#[allow(clippy::never_loop)] // single-iteration loop preserving the old prefix-loop breaks
pub fn apply_linked_varying_compatibility(vert_src: &str, frag_src: &str) -> String {
    // Fragment varying widths by name (widest declaration wins for a
    // repeated name), grouped declarators included; comments ignored.
    // Joined logical lines: a wrapped grouped declaration's continuation
    // declarators (`varying vec4 v_A,\n v_B;`) are on the list too.
    let mut frag_widths: HashMap<String, usize> = HashMap::new();
    // Whole-source masked twin of the joined lines (aligned 1:1):
    // block-comment state carried across pass-through lines blanks a
    // declaration sitting on a continuation line of a multi-line
    // `/* … */`, which a per-line strip (starting outside every block
    // comment on each line) read as live code and registered as a
    // vec4 varying. `//` tails are blanked there too.
    let joined_frag = joined_varying_decl_lines(frag_src);
    let masked_frag_src = strip_comments(&joined_frag.join("\n"));
    let masked_frag_lines: Vec<&str> = masked_frag_src.split('\n').collect();
    for (line_idx, _line) in joined_frag.iter().enumerate() {
        let masked_line = masked_frag_lines.get(line_idx).copied().unwrap_or("");
        // Statement-boundary segments: a declaration after a same-line
        // statement (`float x; varying vec4 v_X;`) parses from its own
        // segment, and the declarator list is split at its terminating
        // `;` so a same-line tail (`varying vec4 v_X; void main(){}`)
        // never tokenizes into the declarator name (`v_X;`).
        // Masked split: a `;`/`{`/`}` inside a block comment is not a
        // boundary (offsets are irrelevant here — names come from the
        // masked segments themselves).
        for seg in masked_line.split([';', '{', '}']) {
            if let Some((_, frag_width, rest)) =
                parse_varying_decl(seg.trim()).filter(|decl| matches!(decl.0, "varying" | "in"))
            {
                for segment in split_top_level_commas(rest.trim()) {
                    // Comment-led declarator (`varying vec4 a, /*c*/ v_B;`):
                    // mask comments before taking the name token, or the
                    // comment itself reads as the declarator name.
                    let masked_seg = strip_comments(segment);
                    if let Some(token) = masked_seg.split_whitespace().next() {
                        let base = token
                            .split(['[', ';', '{', '}', ','])
                            .next()
                            .unwrap_or(token)
                            .trim();
                        if is_ident(base) {
                            let entry = frag_widths.entry(base.to_string()).or_insert(frag_width);
                            if frag_width > *entry {
                                *entry = frag_width;
                            }
                        }
                    }
                }
            }
        }
    }

    if frag_widths.is_empty() {
        return vert_src.to_string();
    }

    let mut upgraded_names: Vec<String> = Vec::new();
    let mut upgraded_targets: HashMap<String, usize> = HashMap::new();
    let mut out_lines = Vec::new();

    // Joined logical lines (both stages): upgrading a wrapped grouped
    // declaration rewrites the whole declarator list at once instead
    // of upgrading its first physical line and orphaning the
    // continuation declarator as a bare `v_B;`.
    // Same-line statements: the declaration may sit in a later
    // statement-boundary segment (`void f(){} varying vec2 v_X;`) with
    // code before and/or after it on the physical line. Scan segments
    // split at `;`/`{`/`}` (like the other declaration scans); on a
    // rewrite the prefix stays verbatim, the declaration becomes its
    // own lines, and the tail after the declaration's `;` re-enters
    // the worklist so a second linked declaration on the same line
    // upgrades too.
    // Whole-source masked twin of the joined vertex lines (aligned
    // 1:1, like the fragment scan above): the per-line mask used
    // before started outside every block comment on each line, so a
    // declaration on the CLOSING line of a multi-line `/* … */`
    // (`*/ varying vec2 v_X;`) read `*/` as its first token and
    // never upgraded. Each worklist entry carries its masked core
    // (byte-aligned with the raw core) and its block-start state.
    let joined_vert = joined_varying_decl_lines(vert_src);
    let masked_vert_src = strip_comments(&joined_vert.join("\n"));
    let masked_vert_lines: Vec<&str> = masked_vert_src.split('\n').collect();
    let vert_in_block = line_block_comment_starts(&joined_vert.join("\n"));
    let mut worklist: std::collections::VecDeque<(String, String, bool)> =
        std::collections::VecDeque::new();
    for (line_idx, raw_line) in joined_vert.into_iter().enumerate() {
        let starts_in_block = vert_in_block.get(line_idx).copied().unwrap_or(false);
        let indent_len = raw_line.len() - raw_line.trim_start().len();
        let code_len = split_real_line_comment(raw_line.trim(), starts_in_block)
            .0
            .trim()
            .len();
        let masked_line = masked_vert_lines.get(line_idx).copied().unwrap_or("");
        let masked_core = if indent_len + code_len <= masked_line.len() {
            masked_line[indent_len..indent_len + code_len].to_string()
        } else {
            strip_comments(
                split_real_line_comment(raw_line.trim(), starts_in_block)
                    .0
                    .trim(),
            )
        };
        worklist.push_back((raw_line, masked_core, starts_in_block));
    }
    while let Some((owned_line, owned_masked_core, starts_in_block)) = worklist.pop_front() {
        let line = owned_line.as_str();
        let trimmed = line.trim();
        let indent = &line[..line.len() - line.trim_start().len()];
        let core = split_real_line_comment(trimmed, starts_in_block).0.trim();
        let masked_core = if owned_masked_core.len() == core.len() {
            owned_masked_core
        } else {
            strip_comments(core)
        };
        let base_of = |seg: &str| {
            // Masked scan (see the fragment scan above): a comment-led
            // declarator segment's first token is the comment, not the name.
            let masked_seg = strip_comments(seg);
            masked_seg
                .split_whitespace()
                .next()
                .unwrap_or("")
                .split(['[', ';', '{', '}', ','])
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        };

        // First statement-boundary segment holding a linked declaration
        // narrower than its fragment width needing the upgrade:
        // `(seg_start, seg_end, lead_end, kind, declarator segments,
        // upgraded names, interp prefix, vert width)` in `core`
        // offsets (`core` aligns with `trimmed` at its start).
        let mut found: Option<(
            usize,
            usize,
            usize,
            String,
            Vec<String>,
            Vec<String>,
            String,
            usize,
        )> = None;
        {
            // Masked boundary scan (byte-length preserving, so offsets
            // still index `core`): a `;`/`{`/`}` inside a block comment
            // is not a statement boundary. `masked_core` is the
            // whole-source mask carried on the worklist entry.
            let mut seg_start = 0usize;
            let mut idx = 0usize;
            while idx <= core.len() {
                let at_end = idx == core.len();
                let boundary = at_end || matches!(masked_core.as_bytes()[idx], b';' | b'{' | b'}');
                if boundary {
                    let _seg = core[seg_start..idx].trim();
                    let masked_seg_text = masked_core[seg_start..idx].trim();
                    if let Some((kind, vert_width, rest)) = parse_varying_decl(masked_seg_text)
                        .filter(|decl| matches!(decl.0, "varying" | "out"))
                    {
                        let segments: Vec<String> = split_top_level_commas(rest.trim())
                            .into_iter()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        let upgraded_here: Vec<String> = segments
                            .iter()
                            .map(|s| base_of(s))
                            .filter(|b| {
                                !b.is_empty()
                                    && frag_widths.get(b).is_some_and(|&fw| fw > vert_width)
                            })
                            .collect();
                        if !upgraded_here.is_empty() {
                            // Preserve interpolation qualifiers
                            // (`flat`/`centroid`/`noperspective`/`sample`, before
                            // or after the storage keyword) in the emitted
                            // declaration: `parse_varying_decl` consumes them
                            // but does not return them, and dropping them
                            // silently switched the varying to smooth
                            // interpolation. `smooth` is the default and stays
                            // implicit (as in the 450 rewrite).
                            let interp_prefix: String = {
                                // Masked scan: a block comment among the
                                // head tokens (`varying /* flat */ vec2 …`)
                                // read as the first token and ended the
                                // qualifier run (or a comment token spelled
                                // like a qualifier counted as one).
                                let masked_seg = masked_seg_text;
                                let cleaned = strip_layout_parens(masked_seg);
                                let mut seen: Vec<&str> = Vec::new();
                                for tok in cleaned.split_whitespace() {
                                    let tok = tok.trim_end_matches(';');
                                    if matches!(
                                        tok,
                                        "flat" | "centroid" | "noperspective" | "sample"
                                    ) {
                                        if !seen.contains(&tok) {
                                            seen.push(tok);
                                        }
                                    } else if matches!(
                                        tok,
                                        "highp"
                                            | "mediump"
                                            | "lowp"
                                            | "smooth"
                                            | "invariant"
                                            | "varying"
                                            | "in"
                                            | "out"
                                    ) {
                                        continue;
                                    } else {
                                        break;
                                    }
                                }
                                if seen.is_empty() {
                                    String::new()
                                } else {
                                    format!("{} ", seen.join(" "))
                                }
                            };
                            // Lead end: offset of the declaration's
                            // first token in `core` (masked slice
                            // leading whitespace = comment bytes). The
                            // raw lead (e.g. a block-comment closing
                            // `*/` on this line) is emitted as the
                            // prefix line so the upgrade cannot drop
                            // it and leave the comment unclosed.
                            let lead_end = seg_start
                                + (masked_core[seg_start..idx].len()
                                    - masked_core[seg_start..idx].trim_start().len());
                            found = Some((
                                seg_start,
                                idx,
                                lead_end,
                                kind.to_string(),
                                segments,
                                upgraded_here,
                                interp_prefix,
                                vert_width,
                            ));
                            break;
                        }
                    }
                    seg_start = idx + 1;
                }
                idx += 1;
            }
        }
        let Some((
            seg_start,
            seg_end,
            lead_end,
            kind,
            segments,
            upgraded_here,
            interp_prefix,
            vert_width,
        )) = found
        else {
            // Bare (compound) assignments to an upgraded varying are
            // rewritten in a second pass below, once every declaration
            // upgrade is known.
            out_lines.push(line.to_string());
            continue;
        };
        // Declaration upgrade. Grouped declarations are split into one line per
        // declarator so only the linked names change width (a grouped `vec2` type is
        // shared by every declarator in GLSL).
        let comment = match split_real_line_comment(line, starts_in_block).1 {
            Some(c) => format!(" //{c}"),
            None => String::new(),
        };
        let _ = seg_start;
        let prefix = trimmed[..lead_end.min(trimmed.len())].trim_end();
        if !prefix.is_empty() {
            out_lines.push(format!("{indent}{prefix}"));
        }
        let suffix_start = if core.as_bytes().get(seg_end) == Some(&b';') {
            seg_end + 1
        } else {
            seg_end
        };
        let suffix = core[suffix_start.min(core.len())..].trim();
        let last = segments.len().saturating_sub(1);
        for (idx, seg) in segments.iter().enumerate() {
            let base = base_of(seg);
            let ty = if upgraded_here.contains(&base) {
                let target = frag_widths.get(&base).copied().unwrap_or(4);
                if target == 1 {
                    "float".to_string()
                } else {
                    format!("vec{target}")
                }
            } else if vert_width == 1 {
                "float".to_string()
            } else {
                format!("vec{vert_width}")
            };
            out_lines.push(format!(
                "{indent}{interp_prefix}{kind} {ty} {seg};{}",
                if idx == last && suffix.is_empty() {
                    comment.clone()
                } else {
                    String::new()
                }
            ));
        }
        for name in &upgraded_here {
            if !upgraded_names.contains(name) {
                upgraded_names.push(name.clone());
            }
            if let Some(&target) = frag_widths.get(name) {
                upgraded_targets.insert(name.clone(), target);
            }
        }
        if !suffix.is_empty() {
            // The suffix re-enters with its whole-source masked core
            // slice (aligned with the trimmed suffix) and the block
            // state at its offset in the original line.
            let raw_suffix = &core[suffix_start.min(core.len())..];
            let lead = raw_suffix.len() - raw_suffix.trim_start().len();
            let masked_suffix_start = (suffix_start + lead).min(masked_core.len());
            let masked_suffix = if masked_core.len() == core.len()
                && masked_suffix_start + suffix.len() <= masked_core.len()
            {
                masked_core[masked_suffix_start..masked_suffix_start + suffix.len()].to_string()
            } else {
                strip_comments(suffix)
            };
            let suffix_in_block =
                block_comment_state_at(trimmed, suffix_start.min(trimmed.len()), starts_in_block);
            worklist.push_front((
                format!("{indent}{suffix}{comment}"),
                masked_suffix,
                suffix_in_block,
            ));
        }
    }

    // Recompute widths *after* the declaration upgrades: an assignment whose RHS reads
    // another upgraded varying (`b = a;`) sees `a` at its new vec4 width, not the
    // pre-upgrade vec2 the first snapshot recorded (which would wrap a vec4 RHS in
    // `vec4(a, 0.0, 1.0)` — too many components).
    let upgraded_src = out_lines.join("\n");
    let mut widths = declared_vector_widths(&upgraded_src);
    for (name, &target) in &upgraded_targets {
        widths.insert(name.clone(), target);
    }
    let array_dims = declared_array_names(&upgraded_src);
    let fn_returns = declared_function_return_widths(&upgraded_src);
    // Logical lines, not physical ones: an assignment split after `=`
    // (`v_X =\n rhs;`) has no `;` on the name's line, so the per-line
    // rewrite never recognised it and the vec2 RHS reached the upgraded
    // vec4 varying unwidened (a GLSL width error).
    logical_line_chunks(&upgraded_src)
        .iter()
        .map(|(_, chunk)| {
            rewrite_linked_assignments_to(
                chunk,
                &upgraded_targets,
                &widths,
                &array_dims,
                &fn_returns,
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Strips leading declaration qualifiers (`const`, `varying`, precision, …)
/// with whitespace-flexible separation: the qualifier must be followed by any
/// whitespace run (tabs included), not a literal single space — `varying\tvec4`
/// or `const  float` otherwise read the qualifier itself as the type token
/// and the declaration vanished from width/integer collection.
fn strip_qualifier_words<'a>(mut rest: &'a str, quals: &[&str]) -> &'a str {
    loop {
        let trimmed = rest.trim_start();
        // A balanced `layout(…)` prefix may lead the declaration or sit
        // between qualifiers (`layout(location = 0) vec4 v`,
        // `in layout(binding = 0) vec4 v`): skip it the same way so the
        // type token every `declared_*` scan splits on is the real type,
        // not `layout`.
        let after_layout = skip_layout_prefix(trimmed);
        if after_layout.len() < trimmed.len() {
            rest = after_layout;
            continue;
        }
        let hit = quals.iter().find(|q| {
            trimmed.starts_with(**q) && trimmed[q.len()..].starts_with(char::is_whitespace)
        });
        match hit {
            Some(q) => rest = trimmed[q.len()..].trim_start(),
            None => return trimmed,
        }
    }
}

/// `s` with every balanced `layout(…)` qualifier removed (replaced by one
/// space): token scans that re-extract a declaration's type token must never
/// read `layout` (or a token inside its parentheses) as the type.
fn strip_layout_parens(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let at_word = s[i..].starts_with("layout")
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'));
        if at_word {
            let after_kw = &s[i + 6..];
            let skipped = after_kw.len() - after_kw.trim_start().len();
            let paren_at = i + 6 + skipped;
            if s[paren_at..].starts_with('(') {
                if let Some(close) = matching_close_after(s[paren_at..].as_bytes(), 0, b'(', b')') {
                    out.push(' ');
                    i = paren_at + close + 1;
                    continue;
                }
            }
        }
        let ch_len = s[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        out.push_str(&s[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// Whole-body code text for the `declared_*` scans: `//` comments
/// stripped per line, lines joined with `\n` so a declaration wrapped
/// across physical lines (`vec4 w1,\n w2;`) scans as one statement —
/// the old per-physical-line scans recorded `w1` and silently dropped
/// the continuation declarator `w2`.
fn joined_declaration_code(src: &str) -> String {
    // Strip `//` line comments and `/* … */` block comments (string-aware:
    // comment openers inside a string literal are data, and a `;`/`{`
    // inside a block comment must not split a declaration segment).
    // Newlines inside a block comment are preserved so wrapped
    // declarations still join across lines; a block comment otherwise
    // collapses to one space so neighbouring tokens cannot glue.
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    // `#…` directive lines are stripped (newline kept): the segment
    // scans split the joined code at `;`/`{`/`}` and read the first
    // token of each segment as the declaration type, so a directive
    // line directly ahead of a declaration glued onto it
    // (`#define N 2\nvec4 v;` read type `#define` and dropped `v`).
    let mut at_line_start = true;
    while i < bytes.len() {
        match bytes[i] {
            b'#' if at_line_start => {
                // Skip to the terminating newline (left for the
                // generic arm, which emits it); a `\` continuation
                // keeps the directive (and the skip) on the next
                // physical line.
                while i < bytes.len() {
                    match bytes[i] {
                        b'\n' => break,
                        b'\\' => {
                            i += 1;
                            if bytes.get(i) == Some(&b'\r') {
                                i += 1;
                            }
                            if bytes.get(i) == Some(&b'\n') {
                                out.push('\n');
                                i += 1;
                            }
                        }
                        _ => i += 1,
                    }
                }
            }
            b'"' => {
                // Copy the string literal verbatim (escapes honoured).
                let start = i;
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => {
                            i += 1;
                            if i < bytes.len() {
                                i += src[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                            }
                        }
                        b'"' => {
                            i += 1;
                            break;
                        }
                        b'\n' => break,
                        _ => {
                            i += src[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                        }
                    }
                }
                out.push_str(&src[start..i]);
                at_line_start = false;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                // Line comment: skip to (but keep) the newline.
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out.push(' ');
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                        i += 1;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        i += 2;
                        break;
                    } else {
                        i += 1;
                    }
                }
                at_line_start = false;
            }
            b if b < 0x80 => {
                if bytes[i] == b'\n' {
                    at_line_start = true;
                } else if !matches!(bytes[i], b' ' | b'\t' | b'\r') {
                    at_line_start = false;
                }
                out.push(b as char);
                i += 1;
            }
            _ => {
                at_line_start = false;
                let ch_len = src[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                out.push_str(&src[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    out
}

/// Struct-body spans `(start, end)` (inside the braces) in comment-stripped
/// `code`, for `struct Name { … }` and anonymous `struct { … }` definitions:
/// field declarations are not variables, so width scans exclude them
/// (mirroring the `decl_types` exclusion in `shader_compat`).
fn struct_body_spans(code: &str) -> Vec<(usize, usize)> {
    let bytes = code.as_bytes();
    let mut ranges = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if &code[start..i] != "struct" {
            continue;
        }
        // Between `struct` and `{`: an optional type name (anonymous
        // structs go straight to `{`).
        let mut j = i;
        while j < bytes.len() && (bytes[j] as char).is_whitespace() {
            j += 1;
        }
        if j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                j += 1;
            }
        }
        if j >= bytes.len() || bytes[j] != b'{' {
            continue;
        }
        let open = j;
        let mut depth = 0i32;
        let mut k = open;
        let mut close = None;
        while k < bytes.len() {
            match bytes[k] {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(k);
                        break;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        if let Some(close) = close {
            ranges.push((open + 1, close));
            i = close + 1;
        }
    }
    ranges
}

/// Declared vector/scalar widths in `src` (line- and statement-scoped declarations,
/// grouped declarators included), used to size linked-varying widening correctly.
fn declared_vector_widths(src: &str) -> HashMap<String, usize> {
    // A name declared with conflicting widths (shadowing across scopes:
    // a global `vec4 v` and a local `vec2 v`) is dropped as ambiguous
    // rather than keeping the first width found: width-driven rewrites
    // (truncation/widening) on the wrong scope's width break valid stores.
    let mut widths: HashMap<String, Option<usize>> = HashMap::new();
    let record_width =
        |widths: &mut HashMap<String, Option<usize>>, name: &str, width: usize| match widths
            .entry(name.to_string())
        {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(Some(width));
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                if *e.get() != Some(width) {
                    *e.get_mut() = None;
                }
            }
        };
    let type_width = |ty: &str| match ty {
        "float" | "int" | "uint" | "bool" | "float1" | "int1" | "uint1" | "bool1" => Some(1),
        "vec2" | "float2" | "int2" | "uint2" | "bool2" | "ivec2" | "uvec2" | "bvec2" => Some(2),
        "vec3" | "float3" | "int3" | "uint3" | "bool3" | "ivec3" | "uvec3" | "bvec3" => Some(3),
        "vec4" | "float4" | "int4" | "uint4" | "bool4" | "ivec4" | "uvec4" | "bvec4" => Some(4),
        _ => None,
    };
    let joined_code = joined_declaration_code(src);
    // Struct fields are not variables: a field `vec4 v;` inside a struct
    // body recorded a width that conflict-cancelled (or shadowed) a real
    // `vec2 v;` variable (mirroring the `decl_types` exclusion).
    let struct_spans = struct_body_spans(&joined_code);
    let in_struct_body = |pos: usize| struct_spans.iter().any(|&(a, b)| pos >= a && pos < b);
    let mut seg_offset = 0usize;
    for segment in joined_code.split([';', '{', '}']) {
        let cur_seg_start = seg_offset;
        seg_offset += segment.len() + 1;
        let first_pos = cur_seg_start + (segment.len() - segment.trim_start().len());
        if in_struct_body(first_pos) {
            continue;
        }
        // Strip `case …:`/`default:` (and brace-less) label prefixes so a
        // declaration right behind a label (`case 1: vec4 v;`) reads its
        // real type token instead of the label.
        let rest = strip_qualifier_words(
            crate::shader_compat::strip_braceless_prefix(segment.trim()),
            &[
                "const",
                "static",
                "varying",
                "uniform",
                "attribute",
                "in",
                "out",
                "highp",
                "mediump",
                "lowp",
                "flat",
                "smooth",
                "centroid",
                "noperspective",
                "sample",
                "invariant",
            ],
        );
        let mut parts = rest.splitn(2, char::is_whitespace);
        let (Some(ty), Some(declarators)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(width) = type_width(ty) else {
            continue;
        };
        for declarator in split_top_level_commas(declarators) {
            let name = declarator
                .split(['[', '='])
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches(',');
            if is_ident(name) {
                record_width(&mut widths, name, width);
            }
        }
    }
    // Function parameters and `for`-init locals are declarations the statement scan
    // above misses: `float f(vec3 v_X)` splits at the `{` into ty `float` with a
    // declarator of `f(vec3 v_X)`, and `for (vec3 v; ...)` starts with the `for`
    // keyword. Scan every parenthesised list (parameter lists and for-headers
    // alike) for `<type> <name>` segments and record their widths the same way.
    {
        let code = joined_code.as_str();
        let bytes = code.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] != b'(' || in_struct_body(i) {
                i += 1;
                continue;
            }
            // Matching `)` for this `(`, if any.
            let mut depth = 0i32;
            let mut close = None;
            for (j, &b) in bytes.iter().enumerate().skip(i) {
                match b {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(close) = close else { break };
            // Grouped declarators in a parameter list / for-init (`vec3 a, b`,
            // `for (int i = 0, j = 0; ...)`) put later names in comma segments with
            // no type of their own: inherit the first declarator's width until a
            // `;` moves the scan out of the init clause into cond/incr clauses.
            let mut inherited_width: Option<usize> = None;
            for segment in split_top_level_commas(&code[i + 1..close]) {
                // A for-header's `;`-separated clauses are separate first segments;
                // the init clause is the one that can declare (`int i = 0`).
                for (clause_idx, clause) in segment.split(';').enumerate() {
                    if clause_idx > 0 {
                        inherited_width = None;
                    }
                    let rest = strip_qualifier_words(
                        clause.trim(),
                        &[
                            "const",
                            "in",
                            "out",
                            "inout",
                            "highp",
                            "mediump",
                            "lowp",
                            "flat",
                            "smooth",
                            "centroid",
                            "noperspective",
                            "sample",
                            "invariant",
                        ],
                    );
                    let mut parts = rest.split_whitespace();
                    let (Some(first), second) = (parts.next(), parts.next()) else {
                        continue;
                    };
                    fn clean_name<'x>(raw: &'x str) -> &'x str {
                        raw.trim_end_matches(',')
                            .split(['[', '='])
                            .next()
                            .unwrap_or("")
                            .trim()
                    }
                    if let (Some(width), Some(name)) = (type_width(first), second) {
                        // The name of `vec3 v_X` / `int i = 0` / `float a[4]`.
                        let name = clean_name(name);
                        if is_ident(name) {
                            record_width(&mut widths, name, width);
                            inherited_width = Some(width);
                        }
                        continue;
                    }
                    // Typeless continuation declarator (`b`, `b = ..`, `b[4]`):
                    // record it at the inherited width.
                    if let Some(width) = inherited_width {
                        let name = clean_name(first);
                        if is_ident(name) {
                            record_width(&mut widths, name, width);
                        }
                    }
                }
            }
            i += 1;
        }
    }
    widths
        .into_iter()
        .filter_map(|(name, width)| width.map(|w| (name, w)))
        .collect()
}

/// Names declared as arrays (with their bracket-group count) in `src`:
/// `vec4 v[4]` → `v: 1`. The widening analysis needs this to tell indexing
/// a *vector* (`v[0]` → scalar) from indexing an *array of vectors*
/// (`arr[0]` → element width) — the declared width alone cannot.
fn declared_array_names(src: &str) -> HashMap<String, usize> {
    let type_width = |ty: &str| match ty {
        "float" | "int" | "uint" | "bool" | "float1" | "int1" | "uint1" | "bool1" => Some(1),
        "vec2" | "float2" | "int2" | "uint2" | "bool2" | "ivec2" | "uvec2" | "bvec2" => Some(2),
        "vec3" | "float3" | "int3" | "uint3" | "bool3" | "ivec3" | "uvec3" | "bvec3" => Some(3),
        "vec4" | "float4" | "int4" | "uint4" | "bool4" | "ivec4" | "uvec4" | "bvec4" => Some(4),
        _ => None,
    };
    // A name recorded with conflicting shapes — different bracket counts
    // in different scopes, or a plain (non-array) declaration shadowing
    // an array one — is dropped as ambiguous (`None`), mirroring
    // `declared_vector_widths`: keeping the max/first shape classified
    // indexing in the shadowing scope by the other scope's declaration.
    let mut dims: HashMap<String, Option<usize>> = HashMap::new();
    let record = |declarator: &str, dims: &mut HashMap<String, Option<usize>>| {
        // Only the declarator head (before any `=`) carries the array
        // brackets; an index in an initializer is not a declaration.
        let head = declarator.split('=').next().unwrap_or(declarator);
        let name = head
            .split('[')
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches(',');
        if !is_ident(name) {
            return;
        }
        if !head.contains('[') {
            // Plain declaration: remember it as a conflicting shape so a
            // same-named array declaration elsewhere drops the name (and
            // an array seen first is dropped when the plain one arrives).
            // `or_insert` alone kept an earlier array shape when the plain
            // shadow came second — indexing in the shadowing scope then
            // classified by the array scope's bracket count.
            match dims.entry(name.to_string()) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(None);
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    e.insert(None);
                }
            }
            return;
        }
        let count = head.matches('[').count().max(1);
        match dims.entry(name.to_string()) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(Some(count));
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                if *e.get() != Some(count) {
                    *e.get_mut() = None;
                }
            }
        }
    };
    // Statement-scoped declarations (grouped declarators included).
    let joined_code = joined_declaration_code(src);
    // Struct fields are not variables (mirroring `declared_vector_widths`):
    // a field array declaration must not record (or conflict-cancel) a
    // same-named real variable's shape.
    let struct_spans = struct_body_spans(&joined_code);
    let in_struct_body = |pos: usize| struct_spans.iter().any(|&(a, b)| pos >= a && pos < b);
    let mut seg_offset = 0usize;
    for segment in joined_code.split([';', '{', '}']) {
        let cur_seg_start = seg_offset;
        seg_offset += segment.len() + 1;
        let first_pos = cur_seg_start + (segment.len() - segment.trim_start().len());
        if in_struct_body(first_pos) {
            continue;
        }
        // Label prefixes (`case 1:` / `default:`) stripped like the
        // width scan above so a labelled array declaration is seen.
        let rest = strip_qualifier_words(
            crate::shader_compat::strip_braceless_prefix(segment.trim()),
            &[
                "const",
                "static",
                "varying",
                "uniform",
                "attribute",
                "in",
                "out",
                "highp",
                "mediump",
                "lowp",
                "flat",
                "smooth",
                "centroid",
                "noperspective",
                "sample",
                "invariant",
            ],
        );
        let mut parts = rest.splitn(2, char::is_whitespace);
        let (Some(ty), Some(declarators)) = (parts.next(), parts.next()) else {
            continue;
        };
        if type_width(ty).is_none() {
            continue;
        }
        for declarator in split_top_level_commas(declarators) {
            // A `(` before any `=`/`[` is a function declarator.
            let head = declarator.split('=').next().unwrap_or(declarator);
            if head.contains('(') {
                continue;
            }
            record(declarator, &mut dims);
        }
    }
    // Function parameters / for-init locals (parenthesised lists).
    {
        let code = joined_code.as_str();
        let bytes = code.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] != b'(' || in_struct_body(i) {
                i += 1;
                continue;
            }
            let mut depth = 0i32;
            let mut close = None;
            for (j, &b) in bytes.iter().enumerate().skip(i) {
                match b {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(close) = close else { break };
            let mut inherited_typed = false;
            for segment in split_top_level_commas(&code[i + 1..close]) {
                for (clause_idx, clause) in segment.split(';').enumerate() {
                    if clause_idx > 0 {
                        inherited_typed = false;
                    }
                    let rest = strip_qualifier_words(
                        clause.trim(),
                        &[
                            "const",
                            "in",
                            "out",
                            "inout",
                            "highp",
                            "mediump",
                            "lowp",
                            "flat",
                            "smooth",
                            "centroid",
                            "noperspective",
                            "sample",
                            "invariant",
                        ],
                    );
                    let mut parts = rest.split_whitespace();
                    let (Some(first), second) = (parts.next(), parts.next()) else {
                        continue;
                    };
                    if type_width(first).is_some() {
                        inherited_typed = true;
                        if let Some(name_tok) = second {
                            record(name_tok, &mut dims);
                        }
                        continue;
                    }
                    if inherited_typed {
                        record(first, &mut dims);
                    }
                }
            }
            i += 1;
        }
    }
    dims.into_iter()
        .filter_map(|(name, count)| count.map(|c| (name, c)))
        .collect()
}

/// Array element widths: `vec4 arr[4]` → `arr: (1 dims, width 4)`;
/// scalar arrays map to width 1. Combines [`declared_array_names`]
/// (bracket-group count) with [`declared_vector_widths`] (the
/// declarator's element type width) so an indexed operand can be
/// sized by its element type instead of always reading scalar.
fn declared_array_element_widths(src: &str) -> HashMap<String, (usize, usize)> {
    let widths = declared_vector_widths(src);
    let base: HashMap<String, (usize, usize)> = declared_array_names(src)
        .into_iter()
        .filter_map(|(name, dims)| widths.get(&name).map(|&w| (name, (dims, w))))
        .collect();
    // Robust overlay: the intersection above only sees declarations
    // whose leading qualifiers both underlying scans strip. An array
    // declared behind a `layout(...)` qualifier, a `static` qualifier,
    // or a brace-less substatement header (`if (c) vec4 arr[4];`,
    // `case 1: vec4 arr[4];`) was invisible to both, so an indexed
    // element operand (`arr[i] * v_TexCoord`) read scalar width 1 and
    // the texcoord splice produced invalid mixed-width arithmetic.
    // Re-scan statement segments with those prefixes stripped; a
    // conflicting shape (different dims/width, or a plain declaration
    // of the same name) drops the name, mirroring the base scans.
    let type_width = |ty: &str| match ty {
        "float" | "int" | "uint" | "bool" | "float1" | "int1" | "uint1" | "bool1" => Some(1),
        "vec2" | "float2" | "int2" | "uint2" | "bool2" | "ivec2" | "uvec2" | "bvec2" => Some(2),
        "vec3" | "float3" | "int3" | "uint3" | "bool3" | "ivec3" | "uvec3" | "bvec3" => Some(3),
        "vec4" | "float4" | "int4" | "uint4" | "bool4" | "ivec4" | "uvec4" | "bvec4" => Some(4),
        _ => None,
    };
    let mut seen: HashMap<String, Option<(usize, usize)>> =
        base.into_iter().map(|(k, v)| (k, Some(v))).collect();
    let joined_code = joined_declaration_code(src);
    // Struct fields are not variables (see `declared_array_names`): a
    // field array must not record (or conflict-cancel) a real variable.
    let struct_spans = struct_body_spans(&joined_code);
    let mut seg_offset = 0usize;
    for segment in joined_code.split([';', '{', '}']) {
        let cur_seg_start = seg_offset;
        seg_offset += segment.len() + 1;
        let first_pos = cur_seg_start + (segment.len() - segment.trim_start().len());
        if struct_spans
            .iter()
            .any(|&(a, b)| first_pos >= a && first_pos < b)
        {
            continue;
        }
        let mut rest = crate::shader_compat::strip_braceless_prefix(segment.trim()).trim();
        for _ in 0..8 {
            let prev_len = rest.len();
            rest = strip_qualifier_words(
                rest,
                &[
                    "const",
                    "static",
                    "varying",
                    "uniform",
                    "attribute",
                    "in",
                    "out",
                    "highp",
                    "mediump",
                    "lowp",
                    "flat",
                    "smooth",
                    "centroid",
                    "noperspective",
                    "sample",
                    "invariant",
                ],
            );
            let t = rest.trim_start();
            if let Some(after_layout) = t.strip_prefix("layout") {
                let a = after_layout.trim_start();
                if a.starts_with('(') {
                    if let Some(close) = matching_close_after(a.as_bytes(), 0, b'(', b')') {
                        rest = a[close + 1..].trim_start();
                    }
                }
            }
            if rest.len() == prev_len {
                break;
            }
        }
        let mut parts = rest.splitn(2, char::is_whitespace);
        let (Some(ty), Some(declarators)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(width) = type_width(ty) else {
            continue;
        };
        for declarator in split_top_level_commas(declarators) {
            let head = declarator.split('=').next().unwrap_or(declarator);
            if head.contains('(') {
                continue;
            }
            let name = head
                .split('[')
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches(',');
            if !is_ident(name) {
                continue;
            }
            let shape = head
                .contains('[')
                .then(|| (head.matches('[').count().max(1), width));
            match seen.entry(name.to_string()) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(shape);
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    if *e.get() != shape {
                        *e.get_mut() = None;
                    }
                }
            }
        }
    }
    seen.into_iter()
        .filter_map(|(name, shape)| shape.map(|s| (name, s)))
        .collect()
}

/// Return widths of functions declared (defined or prototyped) in `src`, by
/// name: `vec4 getPos() { … }` → `getPos: 4`, `float f(float x);` → `f: 1`.
/// A call site counts only when the parenthesised list is followed by `{`
/// or `;` and the token before the callee is a known type — call arguments
/// never look like that. Overloads disagreeing on the return width (not
/// legal GLSL, but cheap to guard) drop the name entirely.
fn declared_function_return_widths(src: &str) -> HashMap<String, usize> {
    let type_width = |ty: &str| match ty {
        "float" | "int" | "uint" | "bool" | "float1" | "int1" | "uint1" | "bool1" => Some(1),
        "vec2" | "float2" | "int2" | "uint2" | "bool2" | "ivec2" | "uvec2" | "bvec2" => Some(2),
        "vec3" | "float3" | "int3" | "uint3" | "bool3" | "ivec3" | "uvec3" | "bvec3" => Some(3),
        "vec4" | "float4" | "int4" | "uint4" | "bool4" | "ivec4" | "uvec4" | "bvec4" => Some(4),
        _ => None,
    };
    let cleaned: String = strip_comments(src);
    let bytes = cleaned.as_bytes();
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut map: HashMap<String, usize> = HashMap::new();
    let mut ambiguous: HashSet<String> = HashSet::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'(' {
            i += 1;
            continue;
        }
        // Callee name ending just before `(`.
        let mut end = i;
        while end > 0 && bytes[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        let mut start = end;
        while start > 0 && is_id(bytes[start - 1]) {
            start -= 1;
        }
        let name = &cleaned[start..end];
        if name.is_empty() || matches!(name, "if" | "while" | "for" | "switch" | "return") {
            i += 1;
            continue;
        }
        // Return-type token before the callee name.
        let mut ty_end = start;
        while ty_end > 0 && bytes[ty_end - 1].is_ascii_whitespace() {
            ty_end -= 1;
        }
        let mut ty_start = ty_end;
        while ty_start > 0 && is_id(bytes[ty_start - 1]) {
            ty_start -= 1;
        }
        let ty_tok = &cleaned[ty_start..ty_end];
        let prev_ok = ty_start == 0
            || !matches!(cleaned.as_bytes()[ty_start - 1], b'.')
                && !is_id(cleaned.as_bytes()[ty_start - 1]);
        let Some(width) = type_width(ty_tok).filter(|_| prev_ok) else {
            i += 1;
            continue;
        };
        let Some(close) = matching_close_after(bytes, i, b'(', b')') else {
            i += 1;
            continue;
        };
        let after = cleaned[close + 1..].trim_start().chars().next();
        if !matches!(after, Some('{') | Some(';')) {
            i += 1;
            continue;
        }
        if ambiguous.contains(name) {
            i += 1;
            continue;
        }
        match map.entry(name.to_string()) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(width);
            }
            std::collections::hash_map::Entry::Occupied(e) => {
                if *e.get() != width {
                    ambiguous.insert(name.to_string());
                    e.remove();
                }
            }
        }
        i += 1;
    }
    map
}

/// Names of declared functions returning an integer type (`int`/`uint`/
/// `ivec*`/`uvec*` and the `intN`/`uintN` spellings), by the same scan
/// shape as [`declared_function_return_widths`]. A `%` operand that is a
/// call to one of these is integer-typed (merged into the integer-name
/// set by the scalar-conversion pass), so `getN(x) % 32` keeps its `%`
/// instead of converting through float `mod()`.
fn declared_int_function_names(src: &str) -> HashSet<String> {
    let is_int_ty = |ty: &str| {
        matches!(
            ty,
            "int"
                | "uint"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
                | "int2"
                | "int1"
                | "int3"
                | "int4"
                | "uint2"
                | "uint1"
                | "uint3"
                | "uint4"
        )
    };
    let cleaned: String = strip_comments(src);
    let bytes = cleaned.as_bytes();
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut map: HashMap<String, String> = HashMap::new();
    let mut ambiguous: HashSet<String> = HashSet::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'(' {
            i += 1;
            continue;
        }
        let mut end = i;
        while end > 0 && bytes[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        let mut start = end;
        while start > 0 && is_id(bytes[start - 1]) {
            start -= 1;
        }
        let name = &cleaned[start..end];
        if name.is_empty() || matches!(name, "if" | "while" | "for" | "switch" | "return") {
            i += 1;
            continue;
        }
        let mut ty_end = start;
        while ty_end > 0 && bytes[ty_end - 1].is_ascii_whitespace() {
            ty_end -= 1;
        }
        let mut ty_start = ty_end;
        while ty_start > 0 && is_id(bytes[ty_start - 1]) {
            ty_start -= 1;
        }
        let ty_tok = &cleaned[ty_start..ty_end];
        let prev_ok = ty_start == 0
            || !matches!(cleaned.as_bytes()[ty_start - 1], b'.')
                && !is_id(cleaned.as_bytes()[ty_start - 1]);
        if !is_int_ty(ty_tok) || !prev_ok {
            i += 1;
            continue;
        }
        let Some(close) = matching_close_after(bytes, i, b'(', b')') else {
            i += 1;
            continue;
        };
        let after = cleaned[close + 1..].trim_start().chars().next();
        if !matches!(after, Some('{') | Some(';')) {
            i += 1;
            continue;
        }
        if ambiguous.contains(name) {
            i += 1;
            continue;
        }
        match map.entry(name.to_string()) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(ty_tok.to_string());
            }
            std::collections::hash_map::Entry::Occupied(e) => {
                // A second declaration with the SAME return type is the
                // same function (a prototype plus its definition, or a
                // sibling declaration in a mutually exclusive branch):
                // only a differing return type makes the name ambiguous.
                if e.get() != ty_tok {
                    ambiguous.insert(name.to_string());
                }
            }
        }
        i += 1;
    }
    map.into_keys().filter(|n| !ambiguous.contains(n)).collect()
}

/// Whether `word` is a built-in whose return type is integer (scalar or
/// vector) regardless of its arguments: bit casts/counts and texture
/// size reads. Type-preserving builtins (`abs`, `clamp`, …) are not
/// listed — their result family follows the arguments.
fn is_known_int_builtin(word: &str) -> bool {
    matches!(
        word,
        "floatBitsToInt"
            | "floatBitsToUint"
            | "textureSize"
            | "findLSB"
            | "findMSB"
            | "bitCount"
            | "bitfieldExtract"
            | "bitfieldReverse"
            | "asint"
            | "asuint"
    )
}

/// Names declared with an integer type (`int`/`uint`/`ivec*`/`uvec*` and the
/// `intN`/`uintN` spellings), statement- and parameter-scoped, grouped
/// declarators included. Used to keep integer `%` unrewritten (GLSL `%` on
/// ints is valid and has the HLSL truncated-remainder semantics `mod()`
/// lacks for negatives). Mirrors [`declared_vector_widths`]' scans.
fn declared_integer_names(src: &str) -> HashSet<String> {
    let is_int_ty = |ty: &str| {
        matches!(
            ty,
            "int"
                | "uint"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
                | "int2"
                | "int1"
                | "int3"
                | "int4"
                | "uint2"
                | "uint1"
                | "uint3"
                | "uint4"
        )
    };
    let is_known_ty = |ty: &str| {
        is_int_ty(ty)
            || matches!(
                ty,
                "float"
                    | "bool"
                    | "vec2"
                    | "vec3"
                    | "vec4"
                    | "float2"
                    | "float1"
                    | "float3"
                    | "float4"
                    | "bool2"
                    | "bool1"
                    | "bool3"
                    | "bool4"
                    | "bvec2"
                    | "bvec3"
                    | "bvec4"
            )
    };
    let mut names: HashSet<String> = HashSet::new();
    // Names also declared with a non-integer type (a shadowing local or
    // parameter of float/bool/vec type): keeping them as integer names
    // made the typed modulo rewrite skip a float `%` in the shadowing
    // scope (and vice versa). Like `declared_vector_widths`, a conflict
    // drops the name entirely; a later integer declaration in another
    // scope does not resurrect it.
    let mut shadowed: HashSet<String> = HashSet::new();
    macro_rules! record_int {
        ($name:expr) => {
            if !shadowed.contains($name) {
                names.insert($name.to_string());
            }
        };
    }
    macro_rules! record_nonint {
        ($name:expr) => {{
            let n = $name.to_string();
            names.remove(&n);
            shadowed.insert(n);
        }};
    }
    fn strip_qualifiers<'a>(rest: &'a str) -> &'a str {
        strip_qualifier_words(
            rest,
            &[
                "const",
                "static",
                "varying",
                "uniform",
                "attribute",
                "in",
                "out",
                "inout",
                "highp",
                "mediump",
                "lowp",
                "flat",
                "smooth",
                "centroid",
                "noperspective",
                "sample",
                "invariant",
            ],
        )
    }
    let clean_name = |raw: &str| -> String {
        raw.split(['[', '='])
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches(',')
            .to_string()
    };
    // Statement-scoped declarations.
    let joined_code = joined_declaration_code(src);
    // Struct fields are not variables (mirroring `declared_vector_widths`):
    // a field `int v;` must not record (or shadow-cancel) a real variable.
    let struct_spans = struct_body_spans(&joined_code);
    let in_struct_body = |pos: usize| struct_spans.iter().any(|&(a, b)| pos >= a && pos < b);
    let mut seg_offset = 0usize;
    for segment in joined_code.split([';', '{', '}']) {
        let cur_seg_start = seg_offset;
        seg_offset += segment.len() + 1;
        let first_pos = cur_seg_start + (segment.len() - segment.trim_start().len());
        if in_struct_body(first_pos) {
            continue;
        }
        // Label prefixes (`case 1:` / `default:`) stripped so a labelled
        // integer declaration is seen (and a labelled non-integer shadow
        // still drops the name).
        let rest = strip_qualifiers(crate::shader_compat::strip_braceless_prefix(segment.trim()));
        let mut parts = rest.splitn(2, char::is_whitespace);
        let (Some(ty), Some(declarators)) = (parts.next(), parts.next()) else {
            continue;
        };
        if is_int_ty(ty) {
            for declarator in split_top_level_commas(declarators) {
                let name = clean_name(declarator);
                if is_ident(&name) {
                    record_int!(&name);
                }
            }
        } else if is_known_ty(ty) {
            for declarator in split_top_level_commas(declarators) {
                let name = clean_name(declarator);
                if is_ident(&name) {
                    record_nonint!(&name);
                }
            }
        }
    }
    // Function parameters and `for`-init locals (parenthesised lists).
    {
        let code = joined_code.as_str();
        let bytes = code.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'(' || in_struct_body(i) {
                i += 1;
                continue;
            }
            let mut depth = 0i32;
            let mut close = None;
            for (j, &b) in bytes.iter().enumerate().skip(i) {
                match b {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(close) = close else { break };
            let mut inherited_is_int: Option<bool> = None;
            for segment in split_top_level_commas(&code[i + 1..close]) {
                for (clause_idx, clause) in segment.split(';').enumerate() {
                    if clause_idx > 0 {
                        inherited_is_int = None;
                    }
                    let rest = strip_qualifiers(clause.trim());
                    let mut parts = rest.split_whitespace();
                    let Some(first) = parts.next() else {
                        continue;
                    };
                    if is_known_ty(first) {
                        inherited_is_int = Some(is_int_ty(first));
                        if let Some(name_tok) = parts.next() {
                            let name = clean_name(name_tok);
                            if is_ident(&name) {
                                if is_int_ty(first) {
                                    record_int!(&name);
                                } else {
                                    record_nonint!(&name);
                                }
                            }
                        }
                        continue;
                    }
                    if inherited_is_int == Some(true) {
                        let name = clean_name(first);
                        if is_ident(&name) {
                            record_int!(&name);
                        }
                    } else if inherited_is_int == Some(false) {
                        let name = clean_name(first);
                        if is_ident(&name) {
                            record_nonint!(&name);
                        }
                    }
                }
            }
            i += 1;
        }
    }
    names
}

/// Known component width of a widening RHS: constructor/macro prefixes, a wide swizzle
/// of the target itself, a lone swizzled identifier, or a lone identifier with a known
/// declared width. Unknown expressions default to the legacy vec2 widening.
fn widening_rhs_width(
    rhs: &str,
    var_name: &str,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
) -> Option<usize> {
    widening_rhs_width_depth(rhs, var_name, widths, array_dims, fn_returns, 0)
}

/// Deepest ternary/binary recursion [`widening_rhs_width_depth`] (and the
/// [`eval_int_expr`] parser) may take before giving up: a pathological
/// `a ? b : c ? d : ...` chain or `-----x` unary run in a Workshop shader
/// must not overflow the render thread's stack.
const MAX_EXPR_RECURSION_DEPTH: usize = 256;

fn widening_rhs_width_depth(
    rhs: &str,
    var_name: &str,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
    recursion_depth: usize,
) -> Option<usize> {
    if recursion_depth > MAX_EXPR_RECURSION_DEPTH {
        return None;
    }
    // Block comments blanked first (`/*cx*/ vec3(x)`, `vec3(/*cx*/ x)`,
    // trailing `/*cx*/`): a comment-led RHS read `/*` as its head token
    // and fell to the unknown width; the mask is byte-preserving, so
    // offsets below still index the cleaned text the recursion sees.
    let cleaned_rhs = strip_comments(rhs);
    let rhs: &str = &cleaned_rhs;
    // Normalise the spellings a constructor can hide behind: outer parens
    // (`(vec4(...))`), a unary sign (`-vec4(...)`), and whitespace before the
    // constructor's `(` (`vec4 (...)`). A ternary whose branches are wide
    // constructors (`c ? vec4(...) : vec3(...)`) widens like its widest branch.
    fn whole_paren<'x>(s: &'x str) -> Option<&'x str> {
        let s = s.trim();
        if !s.starts_with('(') {
            return None;
        }
        let mut depth = 0i32;
        for (i, c) in s.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return (i + 1 == s.len()).then_some(s[1..i].trim());
                    }
                }
                _ => {}
            }
        }
        None
    }
    let mut core = rhs.trim();
    loop {
        if let Some(inner) = whole_paren(core) {
            core = inner;
            continue;
        }
        let t = core.trim_start();
        if let Some(stripped) = t
            .strip_prefix('-')
            .or_else(|| t.strip_prefix('+'))
            .map(str::trim_start)
            .filter(|r| !r.is_empty())
        {
            core = stripped;
            continue;
        }
        core = t;
        break;
    }
    // Top-level ternary: the result width follows the branches.
    {
        let bytes = core.as_bytes();
        let mut depth = 0i32;
        let mut question = None;
        for (i, &b) in bytes.iter().enumerate() {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b'?' if depth <= 0 => {
                    question = Some(i);
                    break;
                }
                _ => {}
            }
        }
        if let Some(q) = question {
            // The branch colon matches this `?`, skipping nested ternaries.
            let mut nested = 0i32;
            let mut d = 0i32;
            let mut colon = None;
            for (i, &b) in bytes.iter().enumerate().skip(q + 1) {
                match b {
                    b'(' | b'[' | b'{' => d += 1,
                    b')' | b']' | b'}' => d -= 1,
                    b'?' if d <= 0 => nested += 1,
                    b':' if d <= 0 => {
                        if nested == 0 {
                            colon = Some(i);
                            break;
                        }
                        nested -= 1;
                    }
                    _ => {}
                }
            }
            if let Some(c) = colon {
                let then_w = widening_rhs_width_depth(
                    core[q + 1..c].trim(),
                    var_name,
                    widths,
                    array_dims,
                    fn_returns,
                    recursion_depth + 1,
                )
                .unwrap_or(2);
                let else_w = widening_rhs_width_depth(
                    core[c + 1..].trim(),
                    var_name,
                    widths,
                    array_dims,
                    fn_returns,
                    recursion_depth + 1,
                )
                .unwrap_or(2);
                return Some(then_w.max(else_w));
            }
        }
    }
    let rhs = core;
    for (prefix, width) in [
        ("vec4(", 4),
        ("float4(", 4),
        ("int4(", 4),
        ("uint4(", 4),
        ("CAST4(", 4),
        ("ivec4(", 4),
        ("uvec4(", 4),
        ("bvec4(", 4),
        ("bool4(", 4),
        ("vec3(", 3),
        ("float3(", 3),
        ("int3(", 3),
        ("uint3(", 3),
        ("CAST3(", 3),
        ("ivec3(", 3),
        ("uvec3(", 3),
        ("bvec3(", 3),
        ("bool3(", 3),
        ("vec2(", 2),
        ("float2(", 2),
        ("int2(", 2),
        ("uint2(", 2),
        ("CAST2(", 2),
        ("ivec2(", 2),
        ("uvec2(", 2),
        ("bvec2(", 2),
        ("bool2(", 2),
        // Scalar constructors are width 1: without them a `float(x)` /
        // `int(x)` RHS fell through to the unknown-call width-4 fail
        // closed below and wrapped a scalar in a 3-component vec4.
        ("float(", 1),
        ("int(", 1),
        ("uint(", 1),
        ("bool(", 1),
        ("vec1(", 1),
        ("float1(", 1),
        ("int1(", 1),
        ("uint1(", 1),
        ("bool1(", 1),
        ("ivec1(", 1),
        ("uvec1(", 1),
        ("bvec1(", 1),
        ("CAST1(", 1),
    ] {
        // Whitespace-flexible: `vec4 (` is the same constructor as `vec4(`.
        let ctor_name = prefix.trim_end_matches('(');
        if let Some(rest) = rhs.strip_prefix(ctor_name) {
            let trimmed = rest.trim_start();
            let open = rest.len() - trimmed.len();
            if trimmed.starts_with('(') {
                // Postfix on the constructor result (`vec4(x).xyz`,
                // `vec3(x)[0]`): the postfix, not the constructor, decides
                // the width — returning the ctor width here widened a
                // vec3 swizzle as vec4. A postfix followed by more
                // expression (`vec4(x).xyz + t`) defers to the binary
                // analysis below instead of returning early.
                if let Some(close) = matching_close_after(rest.as_bytes(), open, b'(', b')') {
                    let after = rest[close + 1..].trim_start();
                    if after.is_empty() {
                        return Some(width);
                    }
                    if let Some(sw) = after.strip_prefix('.') {
                        let run = sw.chars().take_while(|c| "xyzwrgba".contains(*c)).count();
                        let tail = &sw[run..];
                        let terminated = tail
                            .chars()
                            .next()
                            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
                        if (1..=4).contains(&run) && terminated {
                            if tail.trim().is_empty() {
                                return Some(run);
                            }
                            break;
                        }
                    }
                    if after.starts_with('[') {
                        if let Some(bclose) = matching_close_after(after.as_bytes(), 0, b'[', b']')
                        {
                            if after[bclose + 1..].trim().is_empty() {
                                return Some(1);
                            }
                            break;
                        }
                    }
                    // Anything else follows the call (binary op, …): let
                    // the binary-operand analysis below take the widest
                    // operand instead of returning the ctor width blindly.
                    break;
                }
                return Some(width);
            }
        }
    }
    // Numeric literals read as identifiers here (`1`, `42`, `1e3` are
    // all alphanumeric; hex spellings slip past `is_numeric_literal`):
    // a digit-led alphanumeric token can never be an identifier, so
    // check BEFORE `is_ident`, or a bare scalar literal took the
    // unknown-width-2 fallback below.
    if is_numeric_literal(rhs)
        || (rhs.chars().next().is_some_and(|c| c.is_ascii_digit()) && is_ident(rhs))
    {
        return Some(1);
    }
    if is_ident(rhs) {
        return widths.get(rhs).copied().or(Some(2));
    }
    // A bare indexed expression (`v_Y[i]`, `arr[i][j]`): indexing a
    // *vector* yields a scalar (`v_Y[0]` → 1); indexing an *array* yields
    // its element (`vec4 arr[4]; arr[i]` → 4, `arr[i][j]` on a 2-D array →
    // 4). `array_dims` (declared bracket groups) tells the two apart —
    // the declared width alone cannot.
    if rhs.ends_with(']') {
        let mut base = rhs;
        let mut indices = 0usize;
        loop {
            if !base.ends_with(']') {
                break;
            }
            let mut depth = 0i32;
            let mut open = None;
            for (i, &b) in base.as_bytes().iter().enumerate().rev() {
                match b {
                    b']' => depth += 1,
                    b'[' => {
                        depth -= 1;
                        if depth == 0 {
                            open = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(open) = open else { break };
            base = base[..open].trim_end();
            indices += 1;
            if !base.ends_with(']') {
                if is_ident(base) {
                    let dims = array_dims.get(base).copied().unwrap_or(0);
                    if indices <= dims && dims > 0 {
                        // Indexing into (or exactly through) a declared
                        // array: the element width. `indices < dims` is a
                        // partial multi-dim index — element width is the
                        // documented fallback for that rare shape.
                        return widths.get(base).copied().or(Some(2));
                    }
                    // Vector indexing (`vec4 v; v[0]`) or indexing past an
                    // array element into the element vector: scalar.
                    return Some(1);
                }
                break;
            }
        }
    }
    // A lone swizzled identifier (`tmp.xyz`): the swizzle length is the width.
    if let Some((base, swizzle)) = rhs.split_once('.') {
        if is_ident(base) && !swizzle.is_empty() && swizzle.chars().all(|c| "xyzwrgba".contains(c))
        {
            return Some(swizzle.chars().count().min(4));
        }
    }
    // Binary-operand width inference runs *before* the trailing-swizzle
    // heuristic below: a binary RHS ending in a swizzled operand
    // (`vec4(tmp.xyz, 1.0) + t.xyz`) takes its width from its widest
    // operand, not from the trailing swizzle an inner operand happens to
    // end with.
    if let Some(w) = binary_operand_width(
        rhs,
        var_name,
        widths,
        array_dims,
        fn_returns,
        recursion_depth,
    ) {
        return Some(w);
    }
    // Self swizzle (`v_X.xyz * wide`): evaluated only after the binary
    // analysis above, so a wider binary operand wins over the swizzle's
    // own width (`v_X.xy + vec4var` is vec4, not vec2). A lone self
    // reference (`v_X`, `v_X.xyz`) has no binary operator and still lands
    // here.
    if let Some(after) = rhs.strip_prefix(var_name) {
        if let Some(swizzle) = after.strip_prefix('.') {
            let run = swizzle
                .chars()
                .take_while(|c| "xyzwrgba".contains(*c))
                .count();
            if run >= 3 {
                return Some(run.min(4));
            }
            if run > 0 {
                return Some(run);
            }
        }
        if after.trim().is_empty() {
            // The target itself was upgraded to vec4, so reading it yields a vec4.
            return Some(4);
        }
    }
    // A trailing swizzle on a call/index/paren (`getPos().xyz`, `arr[i].xy`): the swizzle
    // is the last thing in the RHS, so its length is the width (a call result has no
    // declared width to look up).
    if let Some(dot) = rhs.rfind('.') {
        let swizzle = &rhs[dot + 1..];
        let before_ok = rhs[..dot]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == ')' || c == ']');
        if before_ok
            && (1..=4).contains(&swizzle.len())
            && swizzle.chars().all(|c| "xyzwrgba".contains(c))
        {
            // Length 1 (`arr[i].x`, `getPos().x`) is a scalar component:
            // the old 2..=4 range let it fall through to the width-2
            // fallback below and wrapped it in a 3-component `vec4(...)`.
            return Some(swizzle.len());
        }
    }
    // A top-level binary expression's width follows its operands (widest
    // operand wins, a constructor operand counting at its own width):
    // `vec4(tmp.xyz, 1.0) + t` is vec4 even though a `.xyz` swizzle sits
    // inside it. Binary analysis must run *before* the widest-swizzle
    // heuristic below, which would otherwise return the inner swizzle's
    // width (3) and miss the vec4 operand.
    if let Some(w) = binary_operand_width(
        rhs,
        var_name,
        widths,
        array_dims,
        fn_returns,
        recursion_depth,
    ) {
        return Some(w);
    }
    // A swizzled operand inside a larger expression (`tmp.xyz * scale`): the widest
    // swizzle operand determines the result width (the other operands are scalars or the
    // same width in the HLSL these shaders were written for).
    let bytes = rhs.as_bytes();
    let mut widest = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'.' {
            let mut j = i + 1;
            while j < bytes.len() && "xyzwrgba".contains(bytes[j] as char) {
                j += 1;
            }
            let run = j - i - 1;
            let terminated =
                j >= bytes.len() || !(bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_');
            // A swizzle immediately indexed (`v.xy[i]`) yields a scalar, not
            // the swizzle width: indexing the swizzled vector selects one
            // component of it.
            let indexed = j < bytes.len() && bytes[j] == b'[';
            if terminated && (2..=4).contains(&run) {
                widest = widest.max(if indexed { 1 } else { run });
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    if widest > 0 {
        return Some(widest);
    }
    // Scalar literal: width 1 (the old blanket fallback widened `x = 0.5`
    // into a vec4 constructor with two filler components).
    if is_numeric_literal(rhs) {
        return Some(1);
    }
    // Compound expression: the width follows its operands (a binary op's
    // result is as wide as its widest operand; a unary sign was already
    // stripped at the top of this function, so the operand's width stands).
    if let Some(w) = binary_operand_width(
        rhs,
        var_name,
        widths,
        array_dims,
        fn_returns,
        recursion_depth,
    ) {
        return Some(w);
    }
    // Bare call RHS (`getPos()`, `texture(…)`): the declared return width
    // when the shader declares the function (`fn_returns`); unknown calls
    // fail closed at width 4 — wrapping a potentially-vec4 result in
    // `vec4(…, 0.0, 1.0)` is a hard GLSL error (too many components),
    // while assuming 4 merely skips the wrap (wrong only for narrower
    // unknown returns, the documented residual).
    {
        let trimmed = rhs.trim();
        let name_end = trimmed
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(trimmed.len());
        let name = &trimmed[..name_end];
        let rest = trimmed[name_end..].trim_start();
        if !name.is_empty() && is_ident(name) && rest.starts_with('(') {
            let open = trimmed.len() - rest.len();
            if matching_close_after(trimmed.as_bytes(), open, b'(', b')') == Some(trimmed.len() - 1)
            {
                // A generated `mod(...)` from an earlier `%` rewrite takes
                // its width from its operands, not the unknown-call
                // fail-closed vec4 below (a scalar `mod(float(a), …)`
                // is width 1).
                if matches!(name, "mod" | "fmod") {
                    let mut best: Option<usize> = None;
                    for arg in split_top_level_commas(&rest[1..rest.len() - 1]) {
                        if let Some(w) = widening_rhs_width_depth(
                            arg,
                            var_name,
                            widths,
                            array_dims,
                            fn_returns,
                            recursion_depth + 1,
                        ) {
                            best = Some(best.unwrap_or(0).max(w));
                        }
                    }
                    if let Some(w) = best {
                        return Some(w);
                    }
                }
                // Scalar constructors (`float(x)`, `float1(x)`, …) are
                // width 1, not unknown calls: the fail-closed vec4
                // below wrapped a scalar RHS in filler components.
                if matches!(
                    name,
                    "float"
                        | "int"
                        | "uint"
                        | "bool"
                        | "vec1"
                        | "float1"
                        | "int1"
                        | "uint1"
                        | "bool1"
                        | "ivec1"
                        | "uvec1"
                        | "bvec1"
                        | "CAST1"
                ) {
                    return Some(1);
                }
                return Some(fn_returns.get(name).copied().unwrap_or(4));
            }
        }
    }
    // Indexing a call/group result (`getPos()[0]`, `(expr)[i]`): the
    // trailing index selects one component of the result vector, so the
    // width is scalar — the bare-call check above misses it (its `)`
    // does not end the RHS) and the width-2 fallback wrapped it in a
    // 3-component `vec4(...)`. Ident-base indexing was resolved earlier
    // (array element vs vector component via `array_dims`).
    if rhs.ends_with(']') {
        let bytes = rhs.as_bytes();
        let mut end = rhs.len();
        let mut stripped_any = false;
        loop {
            let trimmed = rhs[..end].trim_end();
            if !trimmed.ends_with(']') {
                break;
            }
            let Some(open) = matching_open_before(bytes, trimmed.len() - 1, b'[', b']') else {
                break;
            };
            end = open;
            stripped_any = true;
        }
        if stripped_any && rhs[..end].trim_end().ends_with(')') {
            return Some(1);
        }
    }
    Some(2)
}

/// Whether `s` is a plain numeric literal (optional sign, digits with an
/// optional fraction/exponent, optional integer/float suffix).
fn is_numeric_literal(s: &str) -> bool {
    let s = s.trim();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let mut seen_digit = false;
    let mut seen_dot = false;
    while i < bytes.len() {
        match bytes[i] {
            b'0'..=b'9' => {
                seen_digit = true;
                i += 1;
            }
            b'.' if !seen_dot => {
                seen_dot = true;
                i += 1;
            }
            b'e' | b'E' => {
                i += 1;
                if matches!(bytes.get(i), Some(b'+' | b'-')) {
                    i += 1;
                }
                let exp_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == exp_start {
                    return false;
                }
                break;
            }
            _ => break,
        }
    }
    if !seen_digit {
        return false;
    }
    // Optional literal suffix (`f`, `u`, `l` runs).
    while i < bytes.len() && matches!(bytes[i], b'f' | b'F' | b'u' | b'U' | b'l' | b'L') {
        i += 1;
    }
    i == bytes.len()
}

/// Width of a compound RHS from its top-level binary operator: arithmetic
/// (and shift) operands take the widest operand width, comparisons and
/// logicals are scalars. Operators inside brackets, call arguments, index
/// brackets, comments and exponent signs are not binary operators here.
fn binary_operand_width(
    s: &str,
    var_name: &str,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
    depth: usize,
) -> Option<usize> {
    if depth > MAX_EXPR_RECURSION_DEPTH {
        return None;
    }
    let bytes = s.as_bytes();
    let mut bracket = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => bracket += 1,
            b')' | b']' | b'}' => bracket -= 1,
            b'/' if matches!(bytes.get(i + 1), Some(b'/') | Some(b'*')) => {
                // Skip the FULL comment: operators/brackets inside a
                // block (or line) comment are not code and must not
                // count as binary operators or move the bracket depth.
                if bytes[i + 1] == b'*' {
                    i += 2;
                    while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                        i += 1;
                    }
                    i = (i + 2).min(bytes.len());
                } else {
                    i += 2;
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                continue;
            }
            b'*' | b'/' | b'%' | b'+' | b'-' | b'<' | b'>' | b'=' | b'!' | b'&' | b'|'
                if bracket <= 0 =>
            {
                // Multi-character operators first (`==`, `<=`, `&&`, `<<`, …).
                let pair: Option<&[u8; 2]> = bytes
                    .get(i..i + 2)
                    .and_then(|p| <&[u8; 2]>::try_from(p).ok());
                let (oplen, scalar_result) = match pair {
                    Some(b"==") | Some(b"!=") | Some(b"<=") | Some(b">=") | Some(b"&&")
                    | Some(b"||") => (2, true),
                    Some(b"<<") | Some(b">>") => (2, false),
                    _ => {
                        // A lone `=`/`!`/`&`/`|` is not a binary operator here.
                        if !matches!(bytes[i], b'*' | b'/' | b'%' | b'+' | b'-' | b'<' | b'>') {
                            i += 1;
                            continue;
                        }
                        if matches!(bytes[i], b'+' | b'-') {
                            // Unary sign (after an operator/opener/delimiter)
                            // or an exponent sign (`1e-3`): not binary.
                            let prev = s[..i].trim_end().chars().next_back();
                            if prev.is_none_or(|c| {
                                matches!(
                                    c,
                                    '(' | '['
                                        | '{'
                                        | ','
                                        | '?'
                                        | ':'
                                        | '='
                                        | '*'
                                        | '/'
                                        | '+'
                                        | '-'
                                        | '%'
                                        | '<'
                                        | '>'
                                        | '!'
                                        | '&'
                                        | '|'
                                )
                            }) {
                                i += 1;
                                continue;
                            }
                            // Exponent sign: `1e-3`, only for a token that
                            // started as a numeric literal (an identifier
                            // ending in digit+`e` keeps its binary minus).
                            if is_numeric_exponent_sign(bytes, i) {
                                i += 1;
                                continue;
                            }
                        }
                        (1, matches!(bytes[i], b'<' | b'>'))
                    }
                };
                let (left, right) = (&s[..i], &s[i + oplen..]);
                if left.trim().is_empty() || right.trim().is_empty() {
                    i += oplen;
                    continue;
                }
                if scalar_result {
                    return Some(1);
                }
                let lw = widening_rhs_width_depth(
                    left.trim(),
                    var_name,
                    widths,
                    array_dims,
                    fn_returns,
                    depth + 1,
                )
                .unwrap_or(2);
                let rw = widening_rhs_width_depth(
                    right.trim(),
                    var_name,
                    widths,
                    array_dims,
                    fn_returns,
                    depth + 1,
                )
                .unwrap_or(2);
                return Some(lw.max(rw));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Widens the narrower vector operand of a binary RHS whose other
/// operand is already width 4 (`v_X + uv` after the upgrade →
/// `v_X + vec4(uv, 0.0, 0.0)`). Scalar operands are left alone (GLSL
/// broadcasts them), as are comparison/logical RHS shapes at the
/// widening root (their operands are still recursed into).
/// Top-level ternary bounds (`?` index, matching `:` index) of `expr`,
/// skipping bracketed regions and comments. The colon matches the first
/// `?` with nested ternaries accounted (right-associative `a ? b : c ? d
/// : e` binds the second `?` to the else branch).
fn top_level_ternary_bounds(expr: &str) -> Option<(usize, usize)> {
    let bytes = expr.as_bytes();
    let mut bracket = 0i32;
    let mut question = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => break,
            b'(' | b'[' | b'{' => bracket += 1,
            b')' | b']' | b'}' => bracket -= 1,
            b'?' if bracket <= 0 => {
                question = Some(i);
                break;
            }
            _ => {}
        }
        i += 1;
    }
    let q = question?;
    let mut nested = 0i32;
    let mut bracket = 0i32;
    let mut i = q + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => break,
            b'(' | b'[' | b'{' => bracket += 1,
            b')' | b']' | b'}' => bracket -= 1,
            b'?' if bracket <= 0 => nested += 1,
            b':' if bracket <= 0 => {
                if nested == 0 {
                    return Some((q, i));
                }
                nested -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[allow(dead_code)] // vec4-target compat wrapper (tests)
fn widen_narrow_binary_operand(
    rhs: &str,
    var_name: &str,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
) -> Option<String> {
    widen_narrow_binary_operand_depth(rhs, var_name, widths, array_dims, fn_returns, 0, 4)
}

fn widen_narrow_binary_operand_depth(
    rhs: &str,
    var_name: &str,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
    depth: usize,
    target_width: usize,
) -> Option<String> {
    if depth > MAX_EXPR_RECURSION_DEPTH {
        return None;
    }
    let expr = rhs.trim();
    // Whole-parenthesised expression: recurse inside, keep the parens.
    if expr.starts_with('(') {
        if let Some(close) = matching_close_after(expr.as_bytes(), 0, b'(', b')') {
            if close == expr.len() - 1 {
                let inner = expr[1..close].trim();
                let changed = widen_narrow_binary_operand_depth(
                    inner,
                    var_name,
                    widths,
                    array_dims,
                    fn_returns,
                    depth + 1,
                    target_width,
                )?;
                return Some(format!("({changed})"));
            }
        }
    }
    // Ternary root: GLSL requires both branches to share a type, so a
    // mismatched pair (`c ? vec4v : uv`) is widened branch-wise to the
    // widest branch — the binary scan below must not split across the
    // `?`/`:` (its root split would mis-read the branches).
    if let Some((q, c)) = top_level_ternary_bounds(expr) {
        let cond = expr[..q].trim();
        let then_b = expr[q + 1..c].trim();
        let else_b = expr[c + 1..].trim();
        if cond.is_empty() || then_b.is_empty() || else_b.is_empty() {
            return None;
        }
        let then_changed = widen_narrow_binary_operand_depth(
            then_b,
            var_name,
            widths,
            array_dims,
            fn_returns,
            depth + 1,
            target_width,
        );
        let else_changed = widen_narrow_binary_operand_depth(
            else_b,
            var_name,
            widths,
            array_dims,
            fn_returns,
            depth + 1,
            target_width,
        );
        if then_changed.is_some() || else_changed.is_some() {
            return Some(format!(
                "{cond} ? {} : {}",
                then_changed.as_deref().unwrap_or(then_b),
                else_changed.as_deref().unwrap_or(else_b)
            ));
        }
        let tw = widening_rhs_width(then_b, var_name, widths, array_dims, fn_returns);
        let ew = widening_rhs_width(else_b, var_name, widths, array_dims, fn_returns);
        if let (Some(tw), Some(ew)) = (tw, ew) {
            let target = tw.max(ew);
            if tw != ew && target >= 2 {
                let widen = |side: &str, w: usize| -> String {
                    if w == target {
                        side.to_string()
                    } else if w == 1 {
                        // Scalar branch splats (`vec4(s)`), matching the
                        // HLSL ternary the GLSL branch must unify with —
                        // zero-filling (`vec4(s, 0.0, 0.0, 0.0)`) changed
                        // the value instead of widening its type.
                        format!("vec{target}({side})")
                    } else {
                        format!(
                            "vec{target}({side}, {})",
                            vec!["0.0"; target - w].join(", ")
                        )
                    }
                };
                return Some(format!(
                    "{cond} ? {} : {}",
                    widen(then_b, tw),
                    widen(else_b, ew)
                ));
            }
        }
        return None;
    }
    // Root operator: the loosest-binding top-level binary operator (the
    // last one at that precedence, for left associativity). Splitting
    // there — not at the first operator seen — keeps both sides genuine
    // subexpressions, so recursing into both sides and widening a whole
    // side at the root both preserve the parse.
    struct Root {
        at: usize,
        len: usize,
        prec: u8,
        arith: bool,
    }
    let bytes = expr.as_bytes();
    let mut bracket = 0i32;
    let mut root: Option<Root> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => bracket += 1,
            b')' | b']' | b'}' => bracket -= 1,
            b'/' if matches!(bytes.get(i + 1), Some(b'/') | Some(b'*')) => {
                // Skip the FULL comment: operators/brackets inside a
                // block (or line) comment are not code and must not
                // count as binary operators or move the bracket depth.
                if bytes[i + 1] == b'*' {
                    i += 2;
                    while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                        i += 1;
                    }
                    i = (i + 2).min(bytes.len());
                } else {
                    i += 2;
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                continue;
            }
            byte if bracket <= 0 => {
                let pair: Option<&[u8; 2]> = bytes
                    .get(i..i + 2)
                    .and_then(|p| <&[u8; 2]>::try_from(p).ok());
                let cand: Option<(usize, u8, bool)> = match pair {
                    Some(b"||") => Some((2, 1, false)),
                    Some(b"&&") => Some((2, 2, false)),
                    Some(b"<<") | Some(b">>") => Some((2, 8, false)),
                    Some(b"<=") | Some(b">=") => Some((2, 7, false)),
                    Some(b"==") | Some(b"!=") => Some((2, 6, false)),
                    _ => match byte {
                        b'*' | b'/' | b'%' => Some((1, 10, true)),
                        b'+' | b'-' => {
                            let prev = expr[..i].trim_end().chars().next_back();
                            let unary = prev.is_none_or(|c| {
                                matches!(
                                    c,
                                    '(' | '['
                                        | '{'
                                        | ','
                                        | '?'
                                        | ':'
                                        | '='
                                        | '*'
                                        | '/'
                                        | '+'
                                        | '-'
                                        | '%'
                                        | '<'
                                        | '>'
                                        | '!'
                                        | '&'
                                        | '|'
                                )
                            });
                            let exponent = is_numeric_exponent_sign(bytes, i);
                            if unary || exponent {
                                None
                            } else {
                                Some((1, 9, true))
                            }
                        }
                        b'<' | b'>' => Some((1, 7, false)),
                        b'|' => Some((1, 3, false)),
                        b'^' => Some((1, 4, false)),
                        b'&' => Some((1, 5, false)),
                        _ => None,
                    },
                };
                if let Some((len, prec, arith)) = cand {
                    if root.as_ref().is_none_or(|r| prec <= r.prec) {
                        root = Some(Root {
                            at: i,
                            len,
                            prec,
                            arith,
                        });
                    }
                    i += len;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if let Some(op) = root {
        let left = expr[..op.at].trim();
        let right = expr[op.at + op.len..].trim();
        if left.is_empty() || right.is_empty() {
            return None;
        }
        let op_text = &expr[op.at..op.at + op.len];
        let left_changed = widen_narrow_binary_operand_depth(
            left,
            var_name,
            widths,
            array_dims,
            fn_returns,
            depth + 1,
            target_width,
        );
        let right_changed = widen_narrow_binary_operand_depth(
            right,
            var_name,
            widths,
            array_dims,
            fn_returns,
            depth + 1,
            target_width,
        );
        if left_changed.is_some() || right_changed.is_some() {
            return Some(format!(
                "{} {op_text} {}",
                left_changed.as_deref().unwrap_or(left),
                right_changed.as_deref().unwrap_or(right)
            ));
        }
        if !op.arith {
            return None;
        }
        let lw = widening_rhs_width(left, var_name, widths, array_dims, fn_returns);
        let rw = widening_rhs_width(right, var_name, widths, array_dims, fn_returns);
        let widen = |side: &str, w: usize| {
            format!(
                "vec{target_width}({side}, {})",
                vec!["0.0"; target_width - w].join(", ")
            )
        };
        return match (lw, rw) {
            (Some(t), Some(w)) if t == target_width && (2..target_width).contains(&w) => {
                Some(format!("{left} {op_text} {}", widen(right, w)))
            }
            (Some(w), Some(t)) if t == target_width && (2..target_width).contains(&w) => {
                Some(format!("{} {op_text} {right}", widen(left, w)))
            }
            _ => None,
        };
    }
    // No top-level binary operator: recurse into group/call/index
    // interiors so a nested binary mix (`f(v_X + uv)`, `(v_X + uv) * s`
    // survived as a subexpression) still widens.
    for (open_ch, close_ch) in [(b'(', b')'), (b'[', b']')] {
        let mut search = 0usize;
        while let Some(rel) = expr[search..].find(open_ch as char) {
            let open = search + rel;
            let Some(close) = matching_close_after(expr.as_bytes(), open, open_ch, close_ch) else {
                break;
            };
            let inner = &expr[open + 1..close];
            // A call interior is recursed per argument (split at top-level
            // commas): recursing the whole interior as one expression let
            // the root-operator split run across an argument boundary
            // (`f(v_X + uv, s)` widened `uv, s` together; `f(a, v_X + uv)`
            // widened nothing usable).
            let is_call = open_ch == b'('
                && expr[..open]
                    .trim_end()
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            // Constructor interiors are not widened: `vec4(v_X + uv, 1, 1)`
            // widening `uv` to `vec4(uv, 0, 0)` inside the constructor
            // would build a 6-component vec4 (parse failure). Only
            // helper-function call interiors recurse.
            let is_constructor = if is_call {
                let before = expr[..open].trim_end();
                let word_start = before
                    .char_indices()
                    .rev()
                    .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
                    .map(|(i, c)| i + c.len_utf8())
                    .unwrap_or(0);
                let callee = &before[word_start..];
                let base = callee.trim_end_matches(|c: char| c.is_ascii_digit() || c == 'x');
                matches!(
                    base,
                    "vec" | "ivec" | "uvec" | "bvec" | "float" | "int" | "uint" | "bool" | "mat"
                )
            } else {
                false
            };
            if is_constructor {
                search = close + 1;
                continue;
            }
            if is_call {
                let args = split_top_level_commas(inner);
                let mut changed_args: Vec<String> = Vec::with_capacity(args.len());
                let mut any = false;
                for arg in &args {
                    let trimmed = arg.trim();
                    match widen_narrow_binary_operand_depth(
                        trimmed,
                        var_name,
                        widths,
                        array_dims,
                        fn_returns,
                        depth + 1,
                        target_width,
                    ) {
                        Some(changed) => {
                            any = true;
                            changed_args.push(changed);
                        }
                        None => changed_args.push(trimmed.to_string()),
                    }
                }
                if any {
                    return Some(format!(
                        "{}{}{}",
                        &expr[..=open],
                        changed_args.join(", "),
                        &expr[close..]
                    ));
                }
            } else if let Some(changed) = widen_narrow_binary_operand_depth(
                inner,
                var_name,
                widths,
                array_dims,
                fn_returns,
                depth + 1,
                target_width,
            ) {
                // `open`/`close` are byte indices of ASCII delimiters.
                return Some(format!("{}{changed}{}", &expr[..=open], &expr[close..]));
            }
            search = close + 1;
        }
    }
    None
}
/// Widens bare assignments to an upgraded varying wherever a statement starts on the line
/// (`{`, `}`, `;`, `(` or `else` before the name, or line start). Only the single statement's
/// RHS (up to its top-level `;`) is wrapped; any trailing statements keep their text, so a
/// compact line cannot turn into a syntax error. Comparisons, swizzled/indexed targets and
/// declarations (`vec2 v_X = ...`, whose preceding text is a type) are left alone.
fn rewrite_linked_assignments(
    line: &str,
    names: &[String],
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
) -> String {
    // Legacy entry: every named varying upgrades to vec4.
    let targets: HashMap<String, usize> = names.iter().map(|n| (n.clone(), 4)).collect();
    rewrite_linked_assignments_to(line, &targets, widths, array_dims, fn_returns)
}

/// [`rewrite_linked_assignments`] with a per-name target width (the
/// fragment width the vertex varying was upgraded to): a vec3 target
/// wraps with one filler through `vec3(…)`, a vec2 target with two.
fn rewrite_linked_assignments_to(
    line: &str,
    targets: &HashMap<String, usize>,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
) -> String {
    if targets.is_empty() {
        return line.to_string();
    }
    let (mut code, comment) = strip_chunk_comments(line, false);
    // Masked twin for the name search (`strip_comments` is
    // byte-preserving): a varying name inside a block comment
    // (`/* v_X = … */`) must not match as a statement start — searching
    // the raw code rewrote commented assignments. Recomputed after
    // every splice below (offsets into `code` stay valid).
    let mut masked_code = strip_comments(&code);
    let mut changed = false;
    // Sorted for determinism (map iteration order is unspecified).
    let mut ordered_names: Vec<&String> = targets.keys().collect();
    ordered_names.sort();
    for var_name in ordered_names {
        let target_width = targets[var_name.as_str()];
        if target_width < 2 {
            continue;
        }
        let mut search_from = 0usize;
        while let Some(rel) = masked_code[search_from..].find(var_name.as_str()) {
            let idx = search_from + rel;
            search_from = idx + var_name.len();
            let before_ok = masked_code[..idx]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'));
            if !before_ok {
                continue;
            }
            let after_name_masked = &masked_code[idx + var_name.len()..];
            if after_name_masked
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
            {
                continue;
            }
            // An indexed target of an upgraded varying array (`v_X[0] = rhs`): the whole
            // `v_X[<index>]` is the LHS (a swizzle after the index stays excluded above
            // only when it directly follows the name; `v_X[0].xy =` is not widened).
            let target_len = if after_name_masked.starts_with('[') {
                // The LHS ends at the `]` *matching* the `[`: a nested index
                // (`v_X[a[0]] = rhs`) made the first `]` truncate the target
                // mid-expression, so the assignment was never recognised.
                let mut depth = 0i32;
                let mut matching = None;
                for (i, c) in after_name_masked.char_indices() {
                    match c {
                        '[' => depth += 1,
                        ']' => {
                            depth -= 1;
                            if depth == 0 {
                                matching = Some(i);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                match matching {
                    Some(close)
                        if !after_name_masked[close + 1..].trim_start().starts_with('.') =>
                    {
                        var_name.len() + close + 1
                    }
                    _ => continue,
                }
            } else {
                var_name.len()
            };
            let after_name_masked = &masked_code[idx + target_len..];
            // Statement-start detection on the comment-MASKED prefix
            // (`strip_comments` preserves byte length): a terminator or
            // bare-less keyword inside a block comment before the name
            // is comment text, not a boundary (`/* ; */ v_X = …` IS a
            // statement start; `x /* else */ v_X = …` is not), and a
            // block comment ending right before the name must not hide
            // the real preceding boundary.
            let masked_before = &masked_code[..idx];
            let before_trim = masked_before.trim_end();
            // Brace-less substatement keywords (`else`, `do`) also start
            // a statement: `do v_X = uv; while (…)` widens like any
            // other assignment to the upgraded varying.
            let ends_bareless_kw = ["else", "do"].iter().any(|kw| {
                before_trim.strip_suffix(kw).is_some_and(|pre| {
                    pre.chars()
                        .next_back()
                        .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                })
            });
            let stmt_start = before_trim.is_empty()
                || before_trim.ends_with(['{', '}', ';', '(', ')', ':'])
                || ends_bareless_kw;
            if !stmt_start {
                continue;
            }
            // Operator detection on the masked tail: a comment between
            // the name/index and the operator (comments are spaces on
            // the mask, byte-aligned with `code`) must not hide it.
            let rest = after_name_masked.trim_start();
            let op = if rest.starts_with("+=") {
                "+="
            } else if rest.starts_with("-=") {
                "-="
            } else if rest.starts_with("*=") {
                "*="
            } else if rest.starts_with("/=") {
                "/="
            } else if rest.starts_with("%=") {
                "%="
            } else if rest.starts_with('=')
                && !rest[1..].starts_with('=')
                && !rest[1..].starts_with('>')
            {
                "="
            } else {
                continue;
            };
            let rhs_start = idx + target_len + (after_name_masked.len() - rest.len()) + op.len();
            // The statement ends at the first top-level `;`, skipping
            // `/* */` comment contents: a `;` (or bracket) inside a
            // block comment in the RHS (`v_X = f(/* ; */ uv)`) is
            // comment text, not the statement terminator — reading it
            // as the end wrapped a truncated RHS inside the comment.
            let mut depth = 0i32;
            let mut semi = None;
            {
                let bytes = code.as_bytes();
                let mut i = rhs_start;
                while i < bytes.len() {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        i += 2;
                        while i < bytes.len() {
                            if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                        continue;
                    }
                    match bytes[i] {
                        b'(' | b'[' | b'{' => depth += 1,
                        b')' | b']' | b'}' => depth -= 1,
                        b';' if depth <= 0 => {
                            semi = Some(i);
                            break;
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            let Some(semi) = semi else { continue };
            let rhs = code[rhs_start..semi].trim();
            if rhs.is_empty() {
                continue;
            }
            // A vec4-producing RHS (constructor, macro, wide swizzle, or a single
            // identifier of known width >= 4) must not be wrapped: `vec4(vec4, 0.0, 1.0)`
            // has too many components. A vec3-producing RHS takes exactly one filler
            // component, a scalar three; an unknown-width expression keeps the legacy
            // vec2 widening (two components).
            let Some(rhs_width) = widening_rhs_width(rhs, var_name, widths, array_dims, fn_returns)
            else {
                continue;
            };
            if rhs_width >= target_width {
                // Target-width RHS through the upgraded LHS itself with a
                // narrower vector operand (`v_X = v_X + uv`): skipping
                // left a GLSL-invalid vec4+vec2 mix. Widen the narrow
                // operand to the target width instead of wrapping the
                // whole RHS.
                if let Some(widened) = widen_narrow_binary_operand_depth(
                    rhs,
                    var_name,
                    widths,
                    array_dims,
                    fn_returns,
                    0,
                    target_width,
                ) {
                    let lhs = &code[idx..idx + target_len];
                    let replacement = format!("{lhs} {op} {widened}");
                    code = format!("{}{}{}", &code[..idx], replacement, &code[semi..]);
                    masked_code = strip_comments(&code);
                    search_from = idx + replacement.len();
                    changed = true;
                }
                continue;
            }
            let fillers = target_width - rhs_width;
            let suffix = match op {
                "=" => {
                    let mut parts = vec!["0.0"; fillers];
                    if let Some(last) = parts.last_mut() {
                        *last = "1.0";
                    }
                    format!(", {}", parts.join(", "))
                }
                // `*=`/`/=` take the multiplicative identity; `%=` takes
                // 1.0 too (the identity filler), not 0.0 — a 0.0 filler
                // divisor component makes the widened lanes NaN.
                "*=" | "/=" | "%=" => format!(", {}", vec!["1.0"; fillers].join(", ")),
                _ => format!(", {}", vec!["0.0"; fillers].join(", ")),
            };
            let lhs = &code[idx..idx + target_len];
            // A ternary-root RHS gets its narrower branch widened to the
            // widest branch first (the whole-RHS vec4 wrap below cannot
            // repair a mismatched-branch ternary inside it).
            let rhs_repaired = if top_level_ternary_bounds(rhs).is_some() {
                widen_narrow_binary_operand_depth(
                    rhs,
                    var_name,
                    widths,
                    array_dims,
                    fn_returns,
                    0,
                    target_width,
                )
                .unwrap_or_else(|| rhs.to_string())
            } else {
                rhs.to_string()
            };
            let replacement = format!("{lhs} {op} vec{target_width}({rhs_repaired}{suffix})");
            code = format!("{}{}{}", &code[..idx], replacement, &code[semi..]);
            masked_code = strip_comments(&code);
            search_from = idx + replacement.len();
            changed = true;
        }
    }
    if changed {
        format!("{code}{comment}")
    } else {
        line.to_string()
    }
}

/// Rule 5: When the fragment shader declares `varying vec4 v_TexCoord;` (or `vec3`)
/// and performs `v_TexCoord + CAST2(...)`, rewrites bare `v_TexCoord` in binary vec2 arithmetic to `v_TexCoord.xy`.
pub fn apply_fragment_texcoord_compatibility(frag_src: &str) -> String {
    // Scan every declarator: in a grouped `varying vec4 a, v_TexCoord;` the wide
    // texcoord is not the first name. Joined logical lines, so a wrapped
    // continuation declarator (`varying vec4 a,\n v_TexCoord;`) counts too.
    let joined_frag = joined_varying_decl_lines(frag_src);
    // Block-comment start state per joined line: the real-`//` split
    // must not treat a `//` inside a carried-over `/* … */` span as a
    // line comment (the naive `split("//")` truncated code after such
    // a `//` and hid/misread the declaration segment).
    let joined_frag_starts = line_block_comment_starts(&joined_frag.join("\n"));
    let is_wide_texcoord = joined_frag.iter().enumerate().any(|(line_idx, l)| {
        let t = l.trim();
        let starts_in_block = joined_frag_starts.get(line_idx).copied().unwrap_or(false);
        let core = split_real_line_comment(t, starts_in_block).0.trim();
        // Statement-boundary segments, like the linked-varying scan: a
        // declaration sharing its line after a completed statement
        // (`stmt; varying vec4 v_TexCoord;`) never parses whole-line,
        // so the wide check missed it and truncation was skipped.
        // Masked split: boundaries inside block comments don't count.
        strip_comments(core).split([';', '{', '}']).any(|seg| {
            parse_varying_decl(seg.trim())
                .filter(|decl| decl.1 >= 3 && matches!(decl.0, "varying" | "in"))
                .map(|decl| decl.2)
                .is_some_and(|rest| {
                    split_top_level_commas(rest.trim().trim_end_matches(';'))
                        .iter()
                        .any(|seg| {
                            // Masked scan: a comment-led declarator
                            // (`/*c*/ v_TexCoord`) never equals the name
                            // on the raw text.
                            let masked_seg = strip_comments(seg);
                            masked_seg
                                .trim()
                                .split(['[', '=', ';'])
                                .next()
                                .unwrap_or("")
                                .trim()
                                == "v_TexCoord"
                        })
                })
        })
    });

    if !is_wide_texcoord {
        return frag_src.to_string();
    }

    // Preseeded `.xy` rewrites, exempt inside `textureProj`/`textureLodProj`
    // (their UV argument is a vec4 projected coordinate: truncating the
    // texcoord operand to `.xy` would drop the divisor, exactly like the
    // arithmetic path in `truncate_arithmetic_texcoord`).
    const PRESEEDED: &[(&str, &str)] = &[
        ("v_TexCoord + CAST2(", "v_TexCoord.xy + CAST2("),
        ("v_TexCoord - CAST2(", "v_TexCoord.xy - CAST2("),
        ("v_TexCoord * CAST2(", "v_TexCoord.xy * CAST2("),
        ("v_TexCoord + vec2(", "v_TexCoord.xy + vec2("),
        ("v_TexCoord - vec2(", "v_TexCoord.xy - vec2("),
    ];
    let replaced = {
        let mut out = String::with_capacity(frag_src.len() + 16);
        let mut pos = 0usize;
        // Incremental prefix tracker: `inside_sample_call` rescanned
        // (and re-tokenised) the whole prefix per occurrence — O(n^2)
        // on a large fragment shader. The tracker is fed each source
        // byte exactly once up to the current match and its
        // `sample_call` mirrors `inside_sample_call` on that prefix.
        let mut tracker = PrefixTracker::new();
        let mut fed = 0usize;
        loop {
            // Identifier-boundary-aware: `my_v_TexCoord + CAST2(` must
            // not splice `.xy` into the longer identifier.
            let mut search_from = pos;
            let next = loop {
                let found = PRESEEDED
                    .iter()
                    .filter_map(|(from, to)| {
                        frag_src[search_from..]
                            .find(from)
                            .map(|rel| (search_from + rel, *from, *to))
                    })
                    .min_by_key(|(at, _, _)| *at);
                let Some((at, from, to)) = found else {
                    break None;
                };
                let boundary_ok = at == 0
                    || !frag_src.as_bytes()[at - 1].is_ascii_alphanumeric()
                        && frag_src.as_bytes()[at - 1] != b'_';
                if boundary_ok {
                    break Some((at, from, to));
                }
                search_from = at + 1;
            };
            let Some((at, from, to)) = next else {
                out.push_str(&frag_src[pos..]);
                break;
            };
            out.push_str(&frag_src[pos..at]);
            tracker.feed_str(&frag_src[fed..at]);
            fed = at;
            let proj = tracker.sample_call().is_some_and(|n| n.contains("Proj"));
            out.push_str(if proj { from } else { to });
            pos = at + from.len();
        }
        out
    };
    truncate_arithmetic_texcoord(&replaced)
}

/// The innermost texture-sampling call enclosing the end of `src` (any
/// spelling, at any nesting depth below the sampler), if any. The caller
/// needs the *name*: `textureProj`/`textureLodProj`/`textureProjGrad` take
/// vec4 projected coordinates and must never see a `.xy` truncation, while
/// `textureGrad` takes a plain vec2 coordinate like `texture` and truncates.
/// Sampling-builtin spellings returning vec4 (all `texture*` forms
/// including the `*Offset`/`*LodOffset`/`*GradOffset`/`*ProjOffset`
/// family, `texelFetch*`, `textureGather*`, and the legacy
/// `tex2D*`/`texSample2D*` spellings). One predicate shared by the
/// sample-call stacks and the texcoord neighbour-width analysis so
/// a new spelling cannot land in one list and miss the others.
fn is_sampling_call_name(word: &str) -> bool {
    matches!(
        word,
        "texSample2D"
            | "texSample2DLod"
            | "texture"
            | "textureLod"
            | "textureGrad"
            | "textureProj"
            | "textureLodProj"
            | "textureProjGrad"
            | "textureProjLod"
            | "textureBias"
            | "textureProjBias"
            | "texture2D"
            | "tex2D"
            | "tex2DLod"
            | "tex2DProj"
            | "tex2DGrad"
            | "textureOffset"
            | "textureProjOffset"
            | "textureLodOffset"
            | "textureGradOffset"
            | "textureProjGradOffset"
            | "texelFetch"
            | "texelFetchOffset"
            | "textureGather"
            | "textureGatherOffset"
            | "textureGatherOffsets"
    ) || (word.starts_with("texture") && word.ends_with("Offset"))
        // Every `*Proj*` spelling (`textureProjBias`, `textureProjLodBias`,
        // …) takes a vec4 projected coordinate like `textureProj`.
        || (word.starts_with("texture") && word.contains("Proj"))
        || word.starts_with("texelFetch")
        || word.starts_with("textureGather")
}

fn inside_sample_call(src: &str) -> Option<String> {
    let chars: Vec<char> = src.chars().collect();
    let mut stack: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let mut j = i;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] == '(' {
                stack.push(word);
                i = j + 1;
            }
            continue;
        }
        match c {
            '(' => stack.push(String::new()),
            ')' => {
                stack.pop();
            }
            _ => {}
        }
        i += 1;
    }
    stack.into_iter().rev().find(|n| is_sampling_call_name(n))
}

/// Parameter widths of functions declared in `src` (prototypes and
/// definitions), by name and overload: `float f(vec4 c, float s)` ->
/// `f: [[4, 1]]` (one width list per overload, resolved by arity at the call
/// site). Signatures may span lines, so the scan runs over the whole
/// comment-stripped source rather than per line. A parenthesised list counts
/// as a declaration only when its segments carry type tokens (grouped
/// continuation names inherit the previous width); call arguments have no
/// type tokens and are never recorded.
fn declared_function_param_widths(src: &str) -> HashMap<String, Vec<Vec<usize>>> {
    let type_width = |ty: &str| -> Option<usize> {
        match ty {
            "float" | "int" | "uint" | "bool" | "float1" | "int1" | "uint1" | "bool1" => Some(1),
            "vec2" | "float2" | "int2" | "uint2" | "bool2" | "ivec2" | "uvec2" | "bvec2" => Some(2),
            "vec3" | "float3" | "int3" | "uint3" | "bool3" | "ivec3" | "uvec3" | "bvec3" => Some(3),
            "vec4" | "float4" | "int4" | "uint4" | "bool4" | "ivec4" | "uvec4" | "bvec4" => Some(4),
            "mat2" | "mat3" | "mat4" => Some(0),
            _ => None,
        }
    };
    let mut map: HashMap<String, Vec<Vec<usize>>> = HashMap::new();
    let cleaned: String = strip_comments(src);
    {
        let code = cleaned.as_str();
        let bytes = code.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'(' {
                i += 1;
                continue;
            }
            // Callee/declared name: the identifier ending just before `(`.
            let mut end = i;
            while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            let mut start = end;
            while start > 0
                && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
            {
                start -= 1;
            }
            let name = &code[start..end];
            if name.is_empty() || matches!(name, "if" | "while" | "for" | "switch" | "return") {
                i += 1;
                continue;
            }
            let Some(close) = matching_close_after(bytes, i, b'(', b')') else {
                i += 1;
                continue;
            };
            let mut widths: Vec<usize> = Vec::new();
            let mut inherited: Option<usize> = None;
            let mut declared_like = true;
            let mut declared_param_seen = false;
            for segment in split_top_level_commas(&code[i + 1..close]) {
                let clause = segment.split(';').next().unwrap_or(segment).trim();
                if clause.is_empty() {
                    continue;
                }
                let mut rest = clause;
                loop {
                    let mut toks = rest.split_whitespace();
                    let Some(first) = toks.next() else { break };
                    if matches!(
                        first,
                        "in" | "out" | "inout" | "const" | "highp" | "mediump" | "lowp"
                    ) {
                        rest = rest[first.len()..].trim_start();
                        continue;
                    }
                    break;
                }
                let first = rest.split_whitespace().next().unwrap_or("");
                // Unknown parameter types (`sampler2D tex`, a struct type,
                // `...`): skip *that* parameter with a width-0 placeholder
                // (argument indexes of the remaining parameters stay put,
                // and width resolution ignores 0) instead of discarding the
                // whole signature. A segment is an unknown-type parameter
                // when it is two identifier tokens (`Custom name`); call
                // arguments never look like that, so they still reject.
                let unknown_type_param = if clause == "..." {
                    true
                } else if is_ident(first) {
                    rest.split_whitespace()
                        .nth(1)
                        .map(|second| {
                            second
                                .split(['[', '=', '('])
                                .next()
                                .unwrap_or("")
                                .trim_end_matches(',')
                        })
                        .is_some_and(is_ident)
                } else {
                    false
                };
                if let Some(w) = type_width(first) {
                    inherited = Some(w);
                    declared_param_seen = true;
                    widths.push(w);
                } else if unknown_type_param {
                    inherited = Some(0);
                    declared_param_seen = true;
                    widths.push(0);
                } else if let Some(w) = inherited {
                    // Grouped continuation (`vec3 a, b`): a bare declarator
                    // name (no call before any `=`/`[`).
                    let cut = clause.find(['=', '[', '(']).unwrap_or(clause.len());
                    let bare = clause[..cut].trim();
                    if clause[..cut].contains('(') || !is_ident(bare) {
                        declared_like = false;
                        break;
                    }
                    widths.push(w);
                } else {
                    declared_like = false;
                    break;
                }
            }
            if declared_like && declared_param_seen && !widths.is_empty() {
                // Keep every overload (prototype + definition of the same
                // signature dedupes); resolution by arity happens at the
                // call site, so a later overload is not shadowed by the first.
                let overloads = map.entry(name.to_string()).or_default();
                if !overloads.contains(&widths) {
                    overloads.push(widths);
                }
            }
            i += 1;
        }
    }
    map
}

/// Innermost named call enclosing the end of `src`, with the index of the
/// argument being scanned (commas counted at that call's own level).
/// Grouping parens above the call are skipped (the argument index is the
/// call frame's count when the group opened).
#[allow(dead_code)] // superseded by PrefixTracker in truncate_arithmetic_texcoord
fn innermost_enclosing_call(src: &str) -> Option<(String, usize)> {
    enum Frame {
        Call(String, usize),
        Group(usize),
        Index,
        Brace,
    }
    let bytes = src.as_bytes();
    let mut stack: Vec<Frame> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                let mut end = i;
                while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                    end -= 1;
                }
                let mut start = end;
                while start > 0
                    && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
                {
                    start -= 1;
                }
                let word = &src[start..end];
                if !word.is_empty()
                    && !matches!(
                        word,
                        "if" | "while"
                            | "for"
                            | "switch"
                            | "return"
                            | "else"
                            | "do"
                            | "case"
                            | "default"
                    )
                {
                    stack.push(Frame::Call(word.to_string(), 0));
                } else {
                    stack.push(Frame::Group(0));
                }
            }
            b'[' => stack.push(Frame::Index),
            b'{' => stack.push(Frame::Brace),
            b')' => {
                if matches!(stack.last(), Some(Frame::Call(..) | Frame::Group(_))) {
                    stack.pop();
                }
            }
            b']' => {
                if matches!(stack.last(), Some(Frame::Index)) {
                    stack.pop();
                }
            }
            b'}' => {
                if matches!(stack.last(), Some(Frame::Brace)) {
                    stack.pop();
                }
            }
            b',' => match stack.last_mut() {
                Some(Frame::Call(_, count)) | Some(Frame::Group(count)) => *count += 1,
                _ => {}
            },
            _ => {}
        }
        i += 1;
    }
    stack.into_iter().rev().find_map(|f| match f {
        Frame::Call(name, count) => Some((name, count)),
        _ => None,
    })
}

/// Byte offset where the innermost enclosing call's current argument
/// starts in `src` (just after its `(` or the last top-level `,` at that
/// call's own level), mirroring [`innermost_enclosing_call`].
#[allow(dead_code)] // superseded by PrefixTracker in truncate_arithmetic_texcoord
fn enclosing_call_arg_start(src: &str) -> Option<usize> {
    enum Frame {
        Call(usize),
        Group(usize),
        Index,
        Brace,
    }
    let bytes = src.as_bytes();
    let mut stack: Vec<Frame> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                let mut end = i;
                while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                    end -= 1;
                }
                let mut start = end;
                while start > 0
                    && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
                {
                    start -= 1;
                }
                let word = &src[start..end];
                if !word.is_empty()
                    && !matches!(
                        word,
                        "if" | "while"
                            | "for"
                            | "switch"
                            | "return"
                            | "else"
                            | "do"
                            | "case"
                            | "default"
                    )
                {
                    stack.push(Frame::Call(i + 1));
                } else {
                    stack.push(Frame::Group(i + 1));
                }
            }
            b'[' => stack.push(Frame::Index),
            b'{' => stack.push(Frame::Brace),
            b')' => {
                if matches!(stack.last(), Some(Frame::Call(..) | Frame::Group(_))) {
                    stack.pop();
                }
            }
            b']' => {
                if matches!(stack.last(), Some(Frame::Index)) {
                    stack.pop();
                }
            }
            b'}' => {
                if matches!(stack.last(), Some(Frame::Brace)) {
                    stack.pop();
                }
            }
            b',' => match stack.last_mut() {
                Some(Frame::Call(arg_start)) | Some(Frame::Group(arg_start)) => {
                    *arg_start = i + 1;
                }
                _ => {}
            },
            _ => {}
        }
        i += 1;
    }
    stack.into_iter().rev().find_map(|f| match f {
        Frame::Call(arg_start) => Some(arg_start),
        _ => None,
    })
}

/// Whether the expression `s` contains, at its top level (not nested in a
/// call argument or index), a vec4-typed operand: a declared vec4
/// identifier (not narrowed by a swizzle/index), a vec4 constructor, or a
/// grouping paren whose own top level carries one. Such an operand fixes
/// the whole expression's width at vec4 regardless of the neighbours
/// immediately adjacent to a texcoord inside it.
fn expr_contains_top_level_vec4(s: &str, widths: &HashMap<String, usize>, depth: usize) -> bool {
    if depth > 32 {
        return false;
    }
    let bytes = s.as_bytes();
    let mut bracket = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' if bracket > 0 => {
                bracket += 1;
                i += 1;
            }
            b')' | b']' | b'}' if bracket > 0 => {
                bracket -= 1;
                i += 1;
            }
            b'(' if bracket <= 0 => {
                // Grouping paren (a named call's `(` is consumed by the
                // identifier branch below and lands here at depth > 0):
                // its interior is a subexpression of this operand.
                if let Some(close) = matching_close_after(bytes, i, b'(', b')') {
                    let inner = &s[i + 1..close];
                    let after = s[close + 1..].trim_start();
                    let narrowed = after.starts_with('[')
                        || after.strip_prefix('.').is_some_and(|sw| {
                            let run = sw.chars().take_while(|c| "xyzwrgba".contains(*c)).count();
                            (1..4).contains(&run)
                        });
                    if !narrowed && expr_contains_top_level_vec4(inner, widths, depth + 1) {
                        return true;
                    }
                    i = close + 1;
                } else {
                    i += 1;
                }
            }
            b'[' if bracket <= 0 => {
                // An index interior does not type the enclosing operand.
                match matching_close_after(bytes, i, b'[', b']') {
                    Some(close) => i = close + 1,
                    None => i += 1,
                }
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let word = &s[start..i];
                let rest = s[i..].trim_start();
                if rest.starts_with('(') {
                    let open = i + (s[i..].len() - rest.len());
                    if let Some(close) = matching_close_after(bytes, open, b'(', b')') {
                        let after = s[close + 1..].trim_start();
                        let narrowed = after.starts_with('[')
                            || after.strip_prefix('.').is_some_and(|sw| {
                                let run =
                                    sw.chars().take_while(|c| "xyzwrgba".contains(*c)).count();
                                (1..4).contains(&run)
                            });
                        if !narrowed
                            && matches!(
                                word,
                                "vec4"
                                    | "float4"
                                    | "int4"
                                    | "uint4"
                                    | "ivec4"
                                    | "uvec4"
                                    | "bvec4"
                                    | "bool4"
                                    | "CAST4"
                            )
                        {
                            return true;
                        }
                        // Other call: its arguments are nested, not top
                        // level — skip the whole call.
                        i = close + 1;
                        continue;
                    }
                    continue;
                }
                if widths.get(word) == Some(&4) {
                    let narrowed = rest.starts_with('[')
                        || rest.strip_prefix('.').is_some_and(|sw| {
                            let run = sw.chars().take_while(|c| "xyzwrgba".contains(*c)).count();
                            (1..4).contains(&run)
                        });
                    if !narrowed {
                        return true;
                    }
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// Total argument count of the innermost call enclosing byte `at` in `src`
/// (the probe continues past `at`, so the count includes arguments after the
/// scanned one), when that call closes within `src`. Used to resolve helper
/// overloads by arity.
#[allow(dead_code)] // superseded by PrefixTracker in truncate_arithmetic_texcoord
fn innermost_call_total_args(src: &str, at: usize) -> Option<usize> {
    enum Frame {
        Call((), usize),
        Group(usize),
        Index,
        Brace,
    }
    let bytes = src.as_bytes();
    let mut stack: Vec<Frame> = Vec::new();
    let mut snapshot: Option<(usize, usize)> = None; // (stack index, arg index)
    let mut commas_after = 0usize;
    let mut closed = false;
    let mut i = 0usize;
    while i <= bytes.len() {
        if i == at && snapshot.is_none() {
            snapshot = stack.iter().enumerate().rev().find_map(|(fi, f)| match f {
                Frame::Call(_, count) => Some((fi, *count)),
                _ => None,
            });
        }
        if i >= bytes.len() {
            break;
        }
        if let Some((fi, _)) = snapshot {
            if stack.len() <= fi {
                closed = true;
                break;
            }
            if bytes[i] == b',' && stack.len() == fi + 1 {
                commas_after += 1;
            }
        }
        match bytes[i] {
            b'(' => {
                let mut end = i;
                while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                    end -= 1;
                }
                let mut start = end;
                while start > 0
                    && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
                {
                    start -= 1;
                }
                let word = &src[start..end];
                if !word.is_empty()
                    && !matches!(
                        word,
                        "if" | "while"
                            | "for"
                            | "switch"
                            | "return"
                            | "else"
                            | "do"
                            | "case"
                            | "default"
                    )
                {
                    stack.push(Frame::Call((), 0));
                } else {
                    stack.push(Frame::Group(0));
                }
            }
            b'[' => stack.push(Frame::Index),
            b'{' => stack.push(Frame::Brace),
            b')' => {
                if matches!(stack.last(), Some(Frame::Call(..) | Frame::Group(_))) {
                    stack.pop();
                }
            }
            b']' => {
                if matches!(stack.last(), Some(Frame::Index)) {
                    stack.pop();
                }
            }
            b'}' => {
                if matches!(stack.last(), Some(Frame::Brace)) {
                    stack.pop();
                }
            }
            b',' => match stack.last_mut() {
                Some(Frame::Call(_, count)) | Some(Frame::Group(count)) => *count += 1,
                _ => {}
            },
            _ => {}
        }
        i += 1;
    }
    let (_, arg_idx) = snapshot?;
    closed.then_some(arg_idx + 1 + commas_after)
}

/// Width of a vector constructor spelling (`vec4`, `CAST3`, …), if exact.
/// Sampling builtins (`texture`, `tex2D`, …) return vec4, so a texcoord
/// next to one must not truncate (the neighbour width is 4, not unknown).
fn texcoord_ctor_width(word: &str) -> Option<usize> {
    if is_sampling_call_name(word) {
        return Some(4);
    }
    match word {
        "float1" | "int1" | "uint1" | "bool1" => Some(1),
        "vec2" | "float2" | "int2" | "uint2" | "bool2" | "ivec2" | "uvec2" | "bvec2" | "CAST2" => {
            Some(2)
        }
        "vec3" | "float3" | "int3" | "uint3" | "bool3" | "ivec3" | "uvec3" | "bvec3" | "CAST3" => {
            Some(3)
        }
        "vec4" | "float4" | "int4" | "uint4" | "bool4" | "ivec4" | "uvec4" | "bvec4" | "CAST4" => {
            Some(4)
        }
        _ => None,
    }
}

/// Width after a postfix chain (`.swizzle` / `[index]`) applied to a
/// value of `width`: a swizzle's length determines the width, an index
/// scalarizes to 1. An invalid swizzle run yields `None`.
fn postfix_chain_width(mut width: Option<usize>, mut rest: &str) -> Option<usize> {
    loop {
        rest = rest.trim_start();
        if let Some(sw) = rest.strip_prefix('.') {
            let run = sw.chars().take_while(|c| "xyzwrgba".contains(*c)).count();
            let after = sw[run.min(sw.len())..].chars().next();
            if !(1..=4).contains(&run)
                || after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return None;
            }
            width = Some(run);
            rest = &sw[run.min(sw.len())..];
        } else if rest.starts_with('[') {
            let Some(close) = matching_close_after(rest.as_bytes(), 0, b'[', b']') else {
                return None;
            };
            width = Some(1);
            rest = &rest[close + 1..];
        } else {
            return width;
        }
    }
}

/// Known width of the factor at the start of `s` (the operand after an
/// operator): constructor, declared identifier (swizzle/index suffixes
/// applied), grouping parens recursed, numeric literal = 1. Calls take
/// their width from the constructor/builtin table or the shader's own
/// declared function return widths (`fn_returns`); unknown shapes yield
/// `None`.
fn texcoord_right_operand_width(
    s: &str,
    widths: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
    array_elems: &HashMap<String, (usize, usize)>,
) -> Option<usize> {
    let mut t = s.trim_start();
    loop {
        if let Some(rest) = t
            .strip_prefix('-')
            .or_else(|| t.strip_prefix('+'))
            .or_else(|| t.strip_prefix('!'))
        {
            t = rest.trim_start();
        } else {
            break;
        }
    }
    if t.is_empty() {
        return None;
    }
    let bytes = t.as_bytes();
    if bytes[0].is_ascii_digit() {
        return Some(1);
    }
    if bytes[0] == b'(' {
        let close = matching_close_after(bytes, 0, b'(', b')')?;
        let inner_w = texcoord_right_operand_width(&t[1..close], widths, fn_returns, array_elems);
        return postfix_chain_width(inner_w, &t[close + 1..]);
    }
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return None;
    }
    let mut end = 0usize;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    let word = &t[..end];
    let rest = t[end..].trim_start();
    if rest.starts_with('(') {
        // Postfix after the call governs: `texture(t, uv).xy` reads
        // width 2, `f(x)[i]` reads scalar — the bare call width (vec4
        // for sampling builtins) suppressed both before.
        let base = texcoord_ctor_width(word).or_else(|| fn_returns.get(word).copied());
        let Some(close) = matching_close_after(rest.as_bytes(), 0, b'(', b')') else {
            return base;
        };
        return postfix_chain_width(base, &rest[close + 1..]);
    }
    if rest.starts_with('.') {
        // Swizzle (then any further postfix, e.g. `[i]` scalarizing the
        // swizzled vector) determines the width.
        return postfix_chain_width(widths.get(word).copied(), rest);
    }
    if rest.starts_with('[') {
        if let Some(&(dims, elem_w)) = array_elems.get(word) {
            // Array element: exactly `dims` index groups read the
            // element width, fewer are a partial multi-index (unknown),
            // more index into the element (postfix scalarizes).
            let mut groups = 0usize;
            let mut r = rest;
            while groups < dims {
                let rr = r.trim_start();
                if !rr.starts_with('[') {
                    break;
                }
                let Some(close) = matching_close_after(rr.as_bytes(), 0, b'[', b']') else {
                    return None;
                };
                groups += 1;
                r = &rr[close + 1..];
            }
            if groups < dims {
                return None;
            }
            return postfix_chain_width(Some(elem_w), r);
        }
        if widths.contains_key(word) {
            // Indexing a declared *vector* value (`color[i]` over a
            // vec4) scalarizes, mirroring
            // `texcoord_left_operand_width`: falling through to the
            // declared width read the vec4 itself, so a neighbouring
            // texcoord beside `v_TexCoord * color[i]` kept vec4 width
            // instead of truncating to `.xy` for the scalar operand.
            // Further postfix (`[j]`, `.x`) walks the scalar through
            // the same chain helper.
            let Some(close) = matching_close_after(rest.as_bytes(), 0, b'[', b']') else {
                return None;
            };
            return postfix_chain_width(Some(1), &rest[close + 1..]);
        }
    }
    widths.get(word).copied()
}

/// Known width of the factor at the end of `s` (the operand before an
/// operator); see [`texcoord_right_operand_width`].
fn texcoord_left_operand_width(
    s: &str,
    widths: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
    array_elems: &HashMap<String, (usize, usize)>,
) -> Option<usize> {
    let t = s.trim_end();
    if t.is_empty() {
        return None;
    }
    let bytes = t.as_bytes();
    let last = bytes[bytes.len() - 1];
    if last.is_ascii_digit() {
        // Whole-token numeric check: only a token that STARTS with a
        // digit is a numeric literal (`2`, `0.5`, `1e3`, `2u`). An
        // identifier ending in a digit (`uv1`, `color2`, a swizzle-free
        // name from `widths`) used to read as scalar width 1 here,
        // truncating a neighbouring texcoord beside a vec operand.
        let mut start = t.len();
        while start > 0
            && (bytes[start - 1].is_ascii_alphanumeric()
                || bytes[start - 1] == b'_'
                || bytes[start - 1] == b'.')
        {
            start -= 1;
        }
        if bytes[start].is_ascii_digit() {
            return Some(1);
        }
        // Identifier-shaped token ending in a digit: fall through to
        // the identifier/swizzle handling below.
    }
    if last == b')' {
        let open = matching_open_before(bytes, bytes.len() - 1, b'(', b')')?;
        let before = t[..open].trim_end();
        // Trailing identifier before the `(`: a constructor/call name.
        let mut start = before.len();
        while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            start -= 1;
        }
        let word = &before[start..];
        if word.is_empty() {
            return texcoord_left_operand_width(
                &t[open + 1..t.len() - 1],
                widths,
                fn_returns,
                array_elems,
            );
        }
        return texcoord_ctor_width(word).or_else(|| fn_returns.get(word).copied());
    }
    if last == b']' {
        // Indexing a *vector* scalarizes (`g_V[0]` over a vec4 reads
        // width 1), but indexing an array of vectors reads the
        // ELEMENT width: `arr[i]` over `vec4 arr[4]` is a vec4
        // operand, so a neighbouring `v_TexCoord` must not be
        // truncated to `.xy` beside it (vec4 * vec2 is invalid). Count
        // the trailing balanced `[...]` groups and compare against
        // the base's declared array dimensions: exactly `dims` groups
        // yield the element, fewer are a partial multi-index (unknown
        // width), more index into the element vector (scalar).
        let mut end = t.len();
        let mut groups = 0usize;
        loop {
            let head = t[..end].trim_end();
            if !head.ends_with(']') {
                break;
            }
            let open = matching_open_before(head.as_bytes(), head.len() - 1, b'[', b']')?;
            groups += 1;
            end = open;
            if !t[..end].trim_end().ends_with(']') {
                break;
            }
        }
        let head = t[..end].trim_end();
        let mut start = head.len();
        while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            start -= 1;
        }
        let base = &head[start..];
        if base.is_empty() || head[..start].trim_end().ends_with('.') {
            // `f(x)[i]`, `(expr)[i]`, a swizzle/member before the
            // index: indexing the resulting vector scalarizes.
            return Some(1);
        }
        return match array_elems.get(base) {
            Some(&(dims, elem_w)) if groups == dims => Some(elem_w),
            Some(&(dims, _)) if groups < dims => None,
            _ => Some(1),
        };
    }
    if !(last.is_ascii_alphanumeric() || last == b'_') {
        return None;
    }
    let mut start = t.len();
    while start > 0
        && (bytes[start - 1].is_ascii_alphanumeric()
            || bytes[start - 1] == b'_'
            || bytes[start - 1] == b'.')
    {
        start -= 1;
    }
    let token = &t[start..];
    if let Some(dot) = token.rfind('.') {
        let sw = &token[dot + 1..];
        if !sw.is_empty() && sw.len() <= 4 && sw.chars().all(|c| "xyzwrgba".contains(c)) {
            return Some(sw.len());
        }
        return None;
    }
    widths.get(token).copied()
}

/// Incremental call-stack tracker over a growing processed prefix,
/// fed each emitted byte exactly once: it carries the state the
/// per-occurrence queries in `truncate_arithmetic_texcoord` used to
/// recompute by rescanning (and copying) the whole prefix
/// (`inside_sample_call`, `innermost_enclosing_call`,
/// `enclosing_call_arg_start` — three full scans per occurrence, on
/// top of the prefix-format copy, i.e. O(N^2) on a large shader).
/// Two frame stacks mirror those helpers' scans byte for byte:
/// `sample_stack` mirrors `inside_sample_call` (named calls by
/// identifier-followed-by-`(`, anonymous groups as `""`, `)` pops
/// any frame), and `frames` mirrors the byte-wise
/// `innermost_enclosing_call` stack (Call/Group/Index/Brace with
/// per-frame argument index and argument start), plus a
/// parentheses-sequence frame id and, on pop, the frame's total
/// argument count recorded in `call_totals` (the value
/// `innermost_call_total_args` computed by scanning the probe text).
struct PrefixTracker {
    sample_stack: Vec<String>,
    sample_cur: Option<String>,
    sample_pending: Option<String>,
    frames: Vec<TrackFrame>,
    pos: usize,
    b_run: String,
    b_last_ident: bool,
    b_last_ws: bool,
    next_frame_id: usize,
    call_totals: HashMap<usize, usize>,
    // Comment/string awareness: bytes inside `//`/`/* … */` comments
    // or string literals never move the frame stacks (a paren/comma/
    // call name inside a comment previously opened/closed phantom
    // calls). The opener byte (`/` or `"`) acts as a whitespace
    // separator — exactly as the byte-preserving masked twin reads —
    // so `textureProj /*c*/ (` still resolves its call name.
    in_line_comment: bool,
    in_block_comment: bool,
    in_string: bool,
    string_escaped: bool,
    pending_slash: bool,
    block_prev_byte: u8,
}

#[derive(Clone)]
enum TrackFrame {
    Call {
        name: String,
        arg_idx: usize,
        arg_start: usize,
        id: usize,
    },
    Group {
        arg_idx: usize,
        arg_start: usize,
    },
    Index,
    Brace,
}

impl PrefixTracker {
    fn new() -> Self {
        Self {
            sample_stack: Vec::new(),
            sample_cur: None,
            sample_pending: None,
            frames: Vec::new(),
            pos: 0,
            b_run: String::new(),
            b_last_ident: false,
            b_last_ws: false,
            next_frame_id: 0,
            call_totals: HashMap::new(),
            in_line_comment: false,
            in_block_comment: false,
            in_string: false,
            string_escaped: false,
            pending_slash: false,
            block_prev_byte: 0,
        }
    }

    fn feed_str(&mut self, s: &str) {
        for &b in s.as_bytes() {
            self.feed_byte(b);
        }
    }

    fn feed_byte(&mut self, b: u8) {
        // Comment/string state (carried across feed calls and lines):
        // comment/string bytes are ignored except for the terminator
        // scan, while `pos` still advances per byte so argument-start
        // offsets stay aligned with the fed text.
        if self.in_line_comment {
            if b == b'\n' {
                self.in_line_comment = false;
                // Fall through: the newline itself is ordinary
                // whitespace for the lookback/sample state below (the
                // tail increments `pos` for it).
            } else {
                self.pos += 1;
                return;
            }
        } else if self.in_block_comment {
            let closes = self.block_prev_byte == b'*' && b == b'/';
            self.block_prev_byte = b;
            if closes {
                self.in_block_comment = false;
            }
            self.pos += 1;
            return;
        } else if self.in_string {
            self.pos += 1;
            if self.string_escaped {
                self.string_escaped = false;
            } else if b == b'\\' {
                self.string_escaped = true;
            } else if b == b'"' || b == b'\n' {
                self.in_string = false;
            }
            return;
        } else if self.pending_slash {
            self.pending_slash = false;
            if b == b'/' {
                self.in_line_comment = true;
                self.pos += 1;
                return;
            }
            if b == b'*' {
                self.in_block_comment = true;
                // Sentinel: the opener's `*` must not pair with a
                // following `/` to close an empty comment (`/*/`).
                self.block_prev_byte = 0;
                self.pos += 1;
                return;
            }
            // A lone `/` (division): fall through and process `b`
            // normally (the slash itself was fed as a separator), but
            // clear the identifier run / pending sample word first:
            // the slash's whitespace feed parked the pre-division word
            // as `sample_pending` (and left it in `b_run`), so a
            // GROUPING paren after the division (`x / (y)`) read that
            // stale word as a call name (`x(...)`) instead.
            self.b_run.clear();
            self.sample_pending = None;
        }
        if b == b'/' || b == b'"' {
            // Possible comment opener (next byte decides for `/`) or a
            // string opener: treat as a whitespace separator (flush a
            // pending identifier run / sample word exactly like a
            // masked-twin space) and defer the stack-processing of
            // this byte, which would be a no-op match arm anyway.
            if b == b'/' {
                self.pending_slash = true;
            } else {
                self.in_string = true;
                self.string_escaped = false;
            }
            self.b_last_ws = true;
            self.b_last_ident = false;
            self.feed_sample_byte(b' ');
            self.pos += 1;
            return;
        }
        // `innermost_*`-style stack first (its `(` word lookback reads
        // the run state of *previous* bytes).
        match b {
            b'(' => {
                let word = if self.b_last_ident || self.b_last_ws {
                    self.b_run.clone()
                } else {
                    String::new()
                };
                let id = self.next_frame_id;
                self.next_frame_id += 1;
                if !word.is_empty()
                    && !matches!(
                        word.as_str(),
                        "if" | "while"
                            | "for"
                            | "switch"
                            | "return"
                            | "else"
                            | "do"
                            | "case"
                            | "default"
                    )
                {
                    self.frames.push(TrackFrame::Call {
                        name: word,
                        arg_idx: 0,
                        arg_start: self.pos + 1,
                        id,
                    });
                } else {
                    self.frames.push(TrackFrame::Group {
                        arg_idx: 0,
                        arg_start: self.pos + 1,
                    });
                }
            }
            b'[' => self.frames.push(TrackFrame::Index),
            b'{' => self.frames.push(TrackFrame::Brace),
            b')' => {
                if matches!(
                    self.frames.last(),
                    Some(TrackFrame::Call { .. } | TrackFrame::Group { .. })
                ) {
                    if let Some(TrackFrame::Call { arg_idx, id, .. }) = self.frames.pop() {
                        self.call_totals.insert(id, arg_idx + 1);
                    }
                }
            }
            b']' => {
                if matches!(self.frames.last(), Some(TrackFrame::Index)) {
                    self.frames.pop();
                }
            }
            b'}' => {
                if matches!(self.frames.last(), Some(TrackFrame::Brace)) {
                    self.frames.pop();
                }
            }
            b',' => match self.frames.last_mut() {
                Some(TrackFrame::Call {
                    arg_idx, arg_start, ..
                })
                | Some(TrackFrame::Group { arg_idx, arg_start }) => {
                    *arg_idx += 1;
                    *arg_start = self.pos + 1;
                }
                _ => {}
            },
            _ => {}
        }
        // Update the lookback run state with this byte.
        if b.is_ascii_whitespace() {
            self.b_last_ws = true;
            self.b_last_ident = false;
        } else if b.is_ascii_alphanumeric() || b == b'_' {
            if !self.b_last_ident {
                self.b_run.clear();
            }
            self.b_run.push(b as char);
            self.b_last_ident = true;
            self.b_last_ws = false;
        } else {
            self.b_run.clear();
            self.b_last_ident = false;
            self.b_last_ws = false;
        }
        self.feed_sample_byte(b);
        self.pos += 1;
    }

    fn sample_fresh(&mut self, b: u8) {
        if b.is_ascii_alphabetic() || b == b'_' {
            self.sample_cur = Some((b as char).to_string());
        } else if b == b'(' {
            self.sample_stack.push(String::new());
        } else if b == b')' {
            self.sample_stack.pop();
        }
    }

    fn feed_sample_byte(&mut self, b: u8) {
        let is_ident_byte = b.is_ascii_alphanumeric() || b == b'_';
        if self.sample_cur.is_some() {
            if is_ident_byte {
                if let Some(cur) = &mut self.sample_cur {
                    cur.push(b as char);
                }
                return;
            }
            let word = self.sample_cur.take().unwrap_or_default();
            if b == b'(' {
                self.sample_stack.push(word);
                return;
            }
            if b.is_ascii_whitespace() {
                self.sample_pending = Some(word);
                return;
            }
            self.sample_fresh(b);
            return;
        }
        if self.sample_pending.is_some() {
            if b.is_ascii_whitespace() {
                return;
            }
            if b == b'(' {
                let word = self.sample_pending.take().unwrap_or_default();
                self.sample_stack.push(word);
                return;
            }
            self.sample_pending = None;
            self.sample_fresh(b);
            return;
        }
        self.sample_fresh(b);
    }

    /// Innermost enclosing named call: `(name, arg index, arg start
    /// offset in the fed prefix, frame id)`.
    fn innermost_call(&self) -> Option<(String, usize, usize, usize)> {
        self.frames.iter().rev().find_map(|f| match f {
            TrackFrame::Call {
                name,
                arg_idx,
                arg_start,
                id,
            } => Some((name.clone(), *arg_idx, *arg_start, *id)),
            _ => None,
        })
    }

    /// Innermost enclosing sample-function name, mirroring
    /// `inside_sample_call`'s result on the fed prefix.
    fn sample_call(&self) -> Option<String> {
        self.sample_stack
            .iter()
            .rev()
            .find(|n| is_sampling_call_name(n))
            .cloned()
    }
}

/// HLSL truncates a wide `v_TexCoord` implicitly when it is an operand of vec2 arithmetic
/// (`(v_TexCoord * 2.0 - 1.0 - center)`); GLSL rejects the mixed widths. Appends `.xy` to every
/// bare `v_TexCoord` that sits directly next to an arithmetic operator.
fn truncate_arithmetic_texcoord(src: &str) -> String {
    const NAME: &str = "v_TexCoord";
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let is_op = |c: char| matches!(c, '*' | '/' | '+' | '-' | '%');
    // Helper functions declared in this shader, for truncating a bare
    // texcoord passed to a narrower parameter (`vec2 uvOf(vec2 uv)`).
    let param_widths = declared_function_param_widths(src);
    let tex_widths = declared_vector_widths(src);
    // Declared helper return widths, so a call neighbour (`helper(...)`
    // returning vec4) counts at its real width in the neighbour checks
    // below instead of reading as unknown (which truncated beside it).
    let fn_returns = declared_function_return_widths(src);
    let array_elems = declared_array_element_widths(src);
    // Single pass over the processed text: `prefix` is the output
    // built so far (previous lines plus the current line's consumed
    // head), and `tracker` is fed every emitted byte exactly once —
    // per-occurrence queries read tracker state instead of copying
    // and rescanning the whole prefix (the old `so_far` format per
    // hit was O(N^2) on a multi-MB shader). A sampling call split
    // across lines (`texture(t,\n v_TexCoord)`) still sees its
    // enclosing call from the earlier lines via the tracker stack.
    let mut prefix = String::with_capacity(src.len() + 16);
    let mut tracker = PrefixTracker::new();
    // Total argument counts per call frame for the *original* source
    // (one pre-pass with the same tracker): the helper-overload
    // resolution reads the enclosing frame's total from here instead
    // of format!-joining the whole remaining file per hit. Frame ids
    // align between the pre-pass and the streaming pass because the
    // emitted text differs from the source only by inserted swizzles
    // (no parens/commas) and newline normalization.
    let call_totals: HashMap<usize, usize> = {
        let mut pre = PrefixTracker::new();
        pre.feed_str(src);
        pre.call_totals
    };
    let all_lines: Vec<&str> = src.lines().collect();
    // Fully comment-masked twin (byte-length + newline preserving):
    // neighbour-char reads below come from here so a block/line comment
    // beside the name (`/*c*/ *`, `+ /*c*/ v_TexCoord`) never masquerades
    // as an operator/delimiter.
    let masked_src = strip_comments(src);
    let mut line_starts: Vec<usize> = vec![0];
    for (i, b) in src.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(i + 1);
        }
    }
    for (line_idx, line) in all_lines.iter().copied().enumerate() {
        let t = line.trim_start();
        if t.starts_with("//") {
            tracker.feed_str(line);
            prefix.push_str(line);
            tracker.feed_str("\n");
            prefix.push('\n');
            continue;
        }
        let mut rest = line;
        if matches!(t.split_whitespace().next(), Some("varying" | "in")) {
            // Declaration head stays verbatim (its declarator must not
            // grow a swizzle), but code after its `;` on the same line
            // (`varying vec4 v_TexCoord; x = v_TexCoord * 2.0;`) still
            // truncates — skipping the whole line lost those uses. A
            // declaration continuing onto later lines has no `;` here
            // and stays verbatim.
            let code_end = line.find("//").unwrap_or(line.len());
            match line[..code_end].find(';') {
                Some(semi) => {
                    tracker.feed_str(&line[..=semi]);
                    prefix.push_str(&line[..=semi]);
                    rest = &line[semi + 1..];
                }
                None => {
                    tracker.feed_str(line);
                    prefix.push_str(line);
                    tracker.feed_str("\n");
                    prefix.push('\n');
                    continue;
                }
            }
        }
        while let Some(idx) = rest.find(NAME) {
            let before = &rest[..idx];
            let after = &rest[idx + NAME.len()..];
            // Emit `before` into the single-pass prefix first: from
            // here on `prefix` is exactly the old accumulated
            // `context + consumed + before` text (fed to the tracker
            // once), and every prefix query below reads it in place.
            tracker.feed_str(before);
            prefix.push_str(before);
            let so_far: &str = &prefix;
            // Global offsets into the fully-masked twin (aligned 1:1
            // with `src`): both neighbours read from masked text.
            let line_start = line_starts[line_idx];
            let rest_start_global = line_start + (line.len() - rest.len());
            let global = rest_start_global + idx;
            let before_masked = &masked_src[rest_start_global..global];
            let after_masked = &masked_src[global + NAME.len()..line_start + line.len()];
            let word_start = !before_masked
                .chars()
                .next_back()
                .is_some_and(|c| is_ident(c) || c == '.');
            let word_end = !after_masked.chars().next().is_some_and(is_ident);
            // The following token may sit on a later line (`v_TexCoord\n * scale`):
            // the masked lookahead skips blank lines and every comment
            // (a trailing `// comment` or a `/* … */` run reads as
            // spaces, never as a `/` operator).
            // Neighbour-width reads use the JOINED multi-line masked
            // context (whole-source prefix/suffix), not the line-local
            // slices: an operator or operand wrapped onto the next line
            // (`vec3col *\n v_TexCoord`, `v_TexCoord *\n vec3col`) left
            // the line-local slices empty and the width fell back to
            // `.xy` beside a vec3 neighbour.
            let before_joined = &masked_src[..global];
            let after_code = &masked_src[global + NAME.len()..];
            let next = masked_src[global + NAME.len()..]
                .trim_start()
                .chars()
                .next();
            let prev = masked_src[..global].trim_end().chars().next_back();
            // A compound assignment (`x += v_TexCoord`) reads as arithmetic too, but its
            // preceding char is `=`; check the two-char operator on this line or the
            // accumulated prefix (masked, both sides).
            let prev_compound = {
                let b = before_masked.trim_end();
                let ctx = masked_src[..global].trim_end();
                ["+=", "-=", "*=", "/=", "%="]
                    .iter()
                    .any(|op| b.ends_with(op) || (b.is_empty() && ctx.ends_with(op)))
            };
            // `a - b` and unary minus both count; `a-- ` never occurs in shaders.
            // (`so_far` is the live processed prefix — see the feed above.)
            let innermost_snapshot = tracker.innermost_call();
            // A bare `v_TexCoord` that forms (part of) a sampling call's UV argument must
            // truncate for every sample spelling (`texSample2DLod`/`textureLod` take a third
            // argument, so the bare use is not always right before `)`), including when a
            // wrapper call sits between it and the sampler (`tex(t, uvOf(v_TexCoord))`).
            // `textureProj`/`textureLodProj` take vec4 projected coordinates:
            // truncating their UV argument to `.xy` would drop the divisor.
            let sample_call = tracker.sample_call();
            let proj_sampled = sample_call.as_ref().is_some_and(|n| n.contains("Proj"));
            let sampled = matches!(prev, Some(',') | Some('('))
                && matches!(next, Some(',') | Some(')'))
                && sample_call.is_some()
                && !proj_sampled;
            // A bare texcoord passed directly as an argument to a helper
            // whose parameter width is known from its declaration in this
            // shader truncates to that width (`uvOf(v_TexCoord)` with a
            // `vec2` parameter -> `uvOf(v_TexCoord.xy)`); unknown callees
            // (builtins, undeclared helpers) are left alone here. Overloads
            // resolve by the call's total arity; when the arity is unknown
            // (call closes past the scanned text) every overload agreeing
            // at this argument index decides.
            // Resolved helper parameter width at this argument (1..=4 when
            // known): width 4 (exact vec4 parameter) must suppress every
            // swizzle, including the sampled-call `.xy` fallback below.
            // The helper width also applies through a unary/binary argument
            // expression whose width is the texcoord's own (`-v_TexCoord`,
            // `v_TexCoord * scale`, `scale * v_TexCoord` with a scalar or
            // vec4 neighbour): the enclosing-call lookup already yields
            // the argument index for those shapes, but the old bare-arg
            // gate (prev/next both delimiters) skipped them and the
            // arithmetic fallback truncated a vec4 helper argument to
            // `.xy`, which then mismatched the vec4 parameter in GLSL.
            // Arbitrary argument expressions: when the enclosing call is a
            // known helper and this argument expression carries a
            // vec4-typed operand at its top level (anywhere in the
            // argument, not only directly beside the texcoord — e.g.
            // `helper(v_TexCoord * uv2 + wide4)`), the helper width
            // decides even though neither immediate neighbour is
            // scalar/vec4.
            let helper_arg_has_vec4 = innermost_snapshot
                .as_ref()
                .is_some_and(|(callee, _, _, _)| param_widths.contains_key(callee))
                && innermost_snapshot.as_ref().is_some_and(|(_, _, start, _)| {
                    let arg_start = *start;
                    let left_arg = &so_far[arg_start..];
                    let mut d = 0i32;
                    let mut end = after_code.len();
                    for (i, c) in after_code.char_indices() {
                        match c {
                            '(' | '[' => d += 1,
                            ')' | ']' => {
                                if d == 0 {
                                    end = i;
                                    break;
                                }
                                d -= 1;
                            }
                            ',' if d == 0 => {
                                end = i;
                                break;
                            }
                            _ => {}
                        }
                    }
                    let right_arg = &after_code[..end];
                    expr_contains_top_level_vec4(left_arg, &tex_widths, 0)
                        || expr_contains_top_level_vec4(right_arg, &tex_widths, 0)
                });
            let helper_applies = {
                let bare =
                    matches!(prev, Some(',') | Some('(')) && matches!(next, Some(',') | Some(')'));
                let unary = matches!(next, Some(',') | Some(')')) && {
                    // Masked prefix scan: a comment between the unary
                    // sign and the name reads as spaces, not as `/`.
                    let mut t = masked_src[..global].trim_end();
                    let mut ok = false;
                    'scan: loop {
                        match t.chars().last() {
                            Some('-' | '+') => {
                                t = t[..t.len() - 1].trim_end();
                            }
                            Some('(' | ',') => {
                                ok = true;
                                break 'scan;
                            }
                            _ => break 'scan,
                        }
                    }
                    ok
                };
                let binary = {
                    let after_trim = after_code.trim_start();
                    let next_op = after_trim.chars().next();
                    let right_w = if matches!(next_op, Some('*' | '/' | '+' | '-' | '%')) {
                        texcoord_right_operand_width(
                            &after_trim[next_op.map_or(0, char::len_utf8)..],
                            &tex_widths,
                            &fn_returns,
                            &array_elems,
                        )
                    } else {
                        None
                    };
                    let prev_is_op = matches!(prev, Some('*' | '/' | '+' | '-' | '%'));
                    let left_w = if prev_is_op {
                        let b = before_joined.trim_end();
                        b.len().checked_sub(1).and_then(|end| {
                            texcoord_left_operand_width(
                                &b[..end],
                                &tex_widths,
                                &fn_returns,
                                &array_elems,
                            )
                        })
                    } else {
                        None
                    };
                    (matches!(prev, Some(',') | Some('(')) && matches!(right_w, Some(1 | 4)))
                        || (prev_is_op
                            && matches!(next, Some(',') | Some(')'))
                            && matches!(left_w, Some(1 | 4)))
                };
                bare || unary || binary || helper_arg_has_vec4
            };
            let helper_width: Option<usize> = if helper_applies {
                innermost_snapshot
                    .clone()
                    .and_then(|(callee, arg_idx, _, frame_id)| {
                        let overloads = param_widths.get(&callee)?;
                        let width_at =
                            |ws: &[usize]| ws.get(arg_idx).copied().filter(|w| (1..=4).contains(w));
                        // Total arity of the enclosing call frame from the
                        // pre-pass (no probe copy / whole-suffix rescan per
                        // hit); absent when the frame never closes.
                        let total = call_totals.get(&frame_id).copied();
                        // Exact-width match wins over the first same-arity
                        // overload: HLSL overload resolution picks the parameter
                        // whose width equals the argument's (the texcoord's
                        // declared width) over a truncating conversion.
                        let src_width = tex_widths.get(NAME).copied();
                        let mut width: Option<usize> = None;
                        if let Some(n) = total {
                            let candidates: Vec<&Vec<usize>> =
                                overloads.iter().filter(|ws| ws.len() == n).collect();
                            // Fallback: skip placeholder-width (0) candidates when a
                            // known-width overload exists — taking the first
                            // candidate blindly picked a 0-width parameter and
                            // suppressed the truncation another overload decides.
                            let chosen = src_width
                                .and_then(|sw| {
                                    candidates
                                        .iter()
                                        .find(|ws| ws.get(arg_idx).copied() == Some(sw))
                                        .copied()
                                })
                                .or_else(|| {
                                    candidates
                                        .iter()
                                        .find(|ws| width_at(ws).is_some())
                                        .copied()
                                        .or_else(|| candidates.first().copied())
                                });
                            width = chosen.and_then(|ws| width_at(ws));
                        }
                        if width.is_none()
                            && total.is_none()
                            && src_width.is_some_and(|sw| {
                                overloads
                                    .iter()
                                    .any(|ws| ws.get(arg_idx).copied() == Some(sw))
                            })
                        {
                            width = src_width;
                        }
                        if width.is_none() && total.is_none() {
                            if overloads.len() == 1 {
                                width = width_at(&overloads[0]);
                            } else {
                                // Placeholder width 0 carries no information: skip
                                // it when a known width exists among the overloads.
                                let mut distinct: Vec<usize> = overloads
                                    .iter()
                                    .filter_map(|ws| ws.get(arg_idx).copied())
                                    .filter(|w| *w > 0)
                                    .collect();
                                distinct.sort_unstable();
                                distinct.dedup();
                                if distinct.len() == 1 {
                                    width =
                                        distinct.first().copied().filter(|w| (1..=4).contains(w));
                                }
                            }
                        }
                        width
                    })
            } else {
                None
            };
            let helper_swizzle: Option<&str> = helper_width.and_then(|w| match w {
                1 => Some(".x"),
                2 => Some(".xy"),
                3 => Some(".xyz"),
                // Exact vec4 parameter: no truncation (the old `_`
                // arm wrongly mapped width 4 to `.xyz`).
                _ => None,
            });
            // Binary neighbours decide the truncation width: a vec2 (or
            // scalar/unknown) neighbour truncates to `.xy`, a vec3 neighbour
            // to `.xyz`, and a vec4 neighbour never truncates (the result
            // stays vec4 — appending `.xy` beside a vec4 operand would
            // narrow a vec4 computation and mismatch in GLSL).
            let mut other_widths: Vec<usize> = Vec::new();
            if prev_compound {
                // Joined prefix (see `before_joined`): a compound op or
                // its LHS wrapped onto earlier lines reads here too.
                let lhs_text = before_joined.trim_end();
                let base = ["+=", "-=", "*=", "/=", "%="]
                    .iter()
                    .find_map(|op| lhs_text.strip_suffix(op))
                    .unwrap_or(lhs_text);
                if let Some(w) =
                    texcoord_left_operand_width(base, &tex_widths, &fn_returns, &array_elems)
                {
                    other_widths.push(w);
                }
            } else if prev.is_some_and(is_op) {
                let b = before_joined.trim_end();
                if b.len() > 1 {
                    if let Some(w) = texcoord_left_operand_width(
                        &b[..b.len() - 1],
                        &tex_widths,
                        &fn_returns,
                        &array_elems,
                    ) {
                        other_widths.push(w);
                    }
                }
            }
            if next.is_some_and(is_op) {
                let a = after_code.trim_start();
                if let Some(rest) = a.strip_prefix(|c: char| {
                    c == '*' || c == '/' || c == '+' || c == '-' || c == '%'
                }) {
                    if let Some(w) =
                        texcoord_right_operand_width(rest, &tex_widths, &fn_returns, &array_elems)
                    {
                        other_widths.push(w);
                    }
                }
            }
            // `textureProj`/`textureLodProj` arithmetic is exempt too: the
            // projected UV stays vec4 even beside a vec2 operand (the
            // preseeded rewrite above and `sampled` already honour this).
            let arithmetic_swizzle: Option<&str> = if proj_sampled {
                None
            } else if sampled {
                Some(".xy")
            } else if !other_widths.is_empty() {
                if other_widths.contains(&2) {
                    Some(".xy")
                } else if other_widths.contains(&3) {
                    Some(".xyz")
                } else if other_widths.iter().all(|&w| w == 4) {
                    None
                } else {
                    Some(".xy")
                }
            } else if next.is_some_and(is_op) || prev.is_some_and(is_op) || prev_compound {
                Some(".xy")
            } else {
                None
            };
            let arithmetic = arithmetic_swizzle.is_some() || sampled || helper_swizzle.is_some();
            // `before` was already emitted into the prefix at the top
            // of this iteration; emit the name (and any swizzle) now,
            // feeding the tracker in the same left-to-right pass.
            tracker.feed_str(NAME);
            prefix.push_str(NAME);
            // A following `[` is indexing (`v_TexCoord[0]`), not a whole-vector
            // operand: never splice a swizzle between the name and its index.
            if word_start && word_end && next != Some('.') && next != Some('[') && arithmetic {
                // A known helper parameter width wins over the sampling-call
                // default (`texture(t, uvOf(v_TexCoord))` with a vec3
                // parameter takes `.xyz`, not the sampler's `.xy`). An exact
                // vec4 parameter takes no swizzle at all: the sampled-call
                // `.xy` fallback fires only when the helper width is
                // unknown (or already decided `< 4` above).
                if helper_width != Some(4) {
                    let swizzle = helper_swizzle.or(arithmetic_swizzle).unwrap_or(".xy");
                    tracker.feed_str(swizzle);
                    prefix.push_str(swizzle);
                }
            }
            rest = after;
        }
        tracker.feed_str(rest);
        prefix.push_str(rest);
        tracker.feed_str("\n");
        prefix.push('\n');
    }
    prefix
}

/// Rule 6: Wallpaper Engine compiles shaders with HLSL-style implicit truncation, so stock
/// shaders assign a wider vector to a narrower one (`v_NoiseCoord = v_TexCoord;` with a `vec2`
/// and a `vec4`). For whole-statement assignments between two declared global vectors, adds the
/// swizzle GLSL needs (`v_NoiseCoord = v_TexCoord.xy;`).
/// Resulting width of a truncating-assignment LHS: a bare identifier's
/// declared width, a swizzle's length (`v.xyz` -> 3), or an indexed
/// element's width (array element -> element width, vector index -> 1).
fn truncating_lhs_width(
    lhs: &str,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
) -> Option<usize> {
    let lhs = lhs.trim();
    let base_end = lhs
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(lhs.len());
    let base = &lhs[..base_end];
    if !base
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        return None;
    }
    let rest = lhs[base_end..].trim();
    if rest.is_empty() {
        return widths.get(base).copied();
    }
    let base_w = widths.get(base).copied()?;
    if let Some(sw) = rest.strip_prefix('.') {
        let sw = sw.trim();
        let in_xyz = !sw.is_empty() && sw.chars().all(|c| "xyzw".contains(c));
        let in_rgba = !sw.is_empty() && sw.chars().all(|c| "rgba".contains(c));
        if (in_xyz || in_rgba) && sw.len() <= base_w {
            return Some(sw.len());
        }
        return None;
    }
    if rest.starts_with('[') {
        let bytes = rest.as_bytes();
        let mut i = 0usize;
        let mut groups = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            if bytes[i] != b'[' {
                break;
            }
            let mut depth = 0i32;
            let mut closed = false;
            while i < bytes.len() {
                match bytes[i] {
                    b'[' => depth += 1,
                    b']' => {
                        depth -= 1;
                        if depth == 0 {
                            closed = true;
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            if !closed || depth != 0 {
                return None;
            }
            groups += 1;
        }
        if groups == 0 {
            return None;
        }
        let elem_w = match array_dims.get(base) {
            // `base_w` is the element width: indexing through every array
            // dimension (`arr[0]` of `vec2 arr[4]`, `arr[0][1]` of a 2-D
            // array) still yields the element; one further index enters
            // the element vector and yields a scalar.
            Some(&dims) => {
                if groups <= dims {
                    Some(base_w)
                } else if groups == dims + 1 {
                    Some(1)
                } else {
                    None
                }
            }
            None => (groups == 1).then_some(1),
        }?;
        // Combined index+swizzle (`arr[0].xy`): the swizzle's length is
        // the resulting width (validated against the element width above);
        // the index-only loop breaks at the `.`.
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return Some(elem_w);
        }
        if bytes[i] != b'.' {
            return None;
        }
        let sw = rest[i + 1..].trim();
        let in_xyz = !sw.is_empty() && sw.chars().all(|c| "xyzw".contains(c));
        let in_rgba = !sw.is_empty() && sw.chars().all(|c| "rgba".contains(c));
        if (in_xyz || in_rgba) && sw.len() <= elem_w {
            return Some(sw.len());
        }
        return None;
    }
    None
}

/// Joined logical lines for the per-statement passes: physical lines
/// accumulated until a top-level `;` (paren depth 0, comments stripped
/// for the scan) completes the chunk, so a statement split across lines
/// Splits a chunk's `//` comments off per physical line: a comment in
/// the middle of a wrapped statement (`v_X =\n//pair\nuv;`) must not
/// swallow the code after it (the old whole-chunk `split_once("//")`
/// truncated the code at the first comment). Returns the code text
/// (lines rejoined with `\n`) and the suffix to reattach: a single
/// trailing comment verbatim, or mid-statement comments collected at
/// the end, one per line.
fn strip_chunk_comments(text: &str, leading_space: bool) -> (String, String) {
    // Real `//` positions: a `//` inside a `/* … */` span is block-
    // comment text, not a line comment. Splitting at it moved the
    // span's tail (often the closing `*/`) into the salvaged comment
    // and left the code with an unterminated `/*` that swallowed
    // following code. Block state carries across lines.
    let real_line_comments = |text: &str| -> Vec<usize> {
        let bytes = text.as_bytes();
        let mut positions = Vec::new();
        let mut in_block = false;
        let mut i = 0usize;
        while i < bytes.len() {
            if in_block {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    in_block = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if bytes[i..].starts_with(b"/*") {
                in_block = true;
                i += 2;
                continue;
            }
            if bytes[i..].starts_with(b"//") {
                positions.push(i);
                match text[i..].find('\n') {
                    Some(off) => i += off + 1,
                    None => break,
                }
                continue;
            }
            i += 1;
        }
        positions
    };
    let comment_starts = real_line_comments(text);
    let lines: Vec<&str> = text.lines().collect();
    // Start offset of the last physical line (`lines()` semantics: a
    // trailing newline does not create an extra empty line).
    let last_line_start = if lines.len() <= 1 {
        0
    } else if text.ends_with('\n') {
        text[..text.len() - 1]
            .rfind('\n')
            .map(|p| p + 1)
            .unwrap_or(0)
    } else {
        text.rfind('\n').map(|p| p + 1).unwrap_or(0)
    };
    let mid_comment = comment_starts.iter().any(|&p| p < last_line_start);
    if !mid_comment {
        return match comment_starts.first() {
            Some(&at) => {
                let (a, b) = (&text[..at], &text[at + 2..]);
                (
                    a.to_string(),
                    if leading_space {
                        format!(" //{b}")
                    } else {
                        format!("//{b}")
                    },
                )
            }
            None => (text.to_string(), String::new()),
        };
    }
    let mut code = String::with_capacity(text.len());
    let mut comments: Vec<String> = Vec::new();
    let mut in_block = false;
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            code.push('\n');
        }
        // First `//` on this line outside any block-comment span
        // (state carried from earlier lines); a line handing off in
        // block-comment state carries it to the next line only when
        // no real `//` ends the line first.
        let bytes = l.as_bytes();
        let mut split_at: Option<usize> = None;
        let mut j = 0usize;
        let mut line_in_block = in_block;
        while j < bytes.len() {
            if line_in_block {
                if bytes[j] == b'*' && bytes.get(j + 1) == Some(&b'/') {
                    line_in_block = false;
                    j += 2;
                } else {
                    j += 1;
                }
                continue;
            }
            if bytes[j..].starts_with(b"/*") {
                line_in_block = true;
                j += 2;
                continue;
            }
            if bytes[j..].starts_with(b"//") {
                split_at = Some(j);
                break;
            }
            j += 1;
        }
        in_block = if split_at.is_some() {
            false
        } else {
            line_in_block
        };
        match split_at {
            Some(at) => {
                code.push_str(&l[..at]);
                comments.push(format!("//{}", &l[at + 2..]));
            }
            None => code.push_str(l),
        }
    }
    let suffix = if comments.is_empty() {
        String::new()
    } else {
        format!("\n{}", comments.join("\n"))
    };
    (code, suffix)
}

/// (`x =\n  step(a, b);`) converts as one statement instead of two
/// fragments. Returns `(first_physical_line_index, joined_text)` with
/// the original newlines kept inside the chunk.
fn logical_line_chunks(src: &str) -> Vec<(usize, String)> {
    // Whether the accumulated buffer holds a *pending statement*
    // fragment: unclosed parens, a trailing fragment after the last
    // top-level `;`, or a wrapped line ending in an operator/comma
    // (or containing `=` with no `;` yet). A comment/directive line
    // arriving while a statement is pending sits *inside* the wrapped
    // statement (`v_X =\n//pair\nuv;`, `int x = step(\n//t\na, b)`):
    // flushing there converted the two fragments separately and
    // missed the conversion entirely. A bare block opening
    // (`void main() {`) is not a pending statement — a directive
    // after it stays its own chunk (attaching it swallowed the next
    // statement into the header chunk and broke its conversion).
    let buf_pending = |buf: &str| -> bool {
        // Mask `//` AND `/* … */` comments: a paren/semicolon inside a
        // block comment must not perturb the pending-statement test.
        let joined = strip_comments(buf);
        let mut depth = 0i32;
        let mut last_semi: Option<usize> = None;
        for (i, c) in joined.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ';' if depth <= 0 => last_semi = Some(i + c.len_utf8()),
                _ => {}
            }
        }
        if depth > 0 {
            return true;
        }
        let t = joined.trim();
        match last_semi {
            Some(end) => {
                let trailing = joined[end..].trim();
                !(trailing.is_empty() || trailing.chars().all(|c| c == '{' || c == '}'))
            }
            None => {
                !t.ends_with('{')
                    && (t.ends_with([
                        ',', '(', '=', '+', '-', '*', '/', '%', '<', '>', '!', '&', '|', '?', ':',
                    ]) || t.contains('='))
            }
        }
    };
    let mut chunks = Vec::new();
    let mut buf = String::new();
    let mut start = 0usize;
    let mut started = false;
    let mut depth = 0i32;
    // Comment-masked twin of the source (byte-length preserving, block
    // comments carried across lines): paren counting below reads this
    // view so `(`/`)`/`;` inside `/* … */` spans never desync depth.
    let masked_src = strip_comments(src);
    let masked_lines: Vec<&str> = masked_src.lines().collect();
    let line_starts_in_block = line_block_comment_starts(src);
    for (i, line) in src.lines().enumerate() {
        // Preprocessor directives and comment-only lines are their own
        // chunk: merging them into the next statement would swallow the
        // statement into the directive/comment in the per-line passes.
        // Inside an incomplete wrapped statement they attach to the
        // pending buffer instead (see `buf_complete` above).
        // The test runs on the MASKED line: a `#`/`//` inside a block
        // comment is comment text, not a directive/line comment (the
        // raw test flushed a pending wrapped statement at a `#…` line
        // inside `/* … */`), and a directive after a same-line block
        // comment (`/*c*/ #define …`) is one. A masked-empty line
        // outside a block comment is a comment-only line (`//…` blanks
        // to empty on the mask, as does a same-line block comment).
        let own_chunk = {
            let masked = masked_lines.get(i).copied().unwrap_or(line);
            let masked_t = masked.trim_start();
            let starts_in_block = line_starts_in_block.get(i).copied().unwrap_or(false);
            masked_t.starts_with('#')
                || (masked_t.is_empty() && !line.trim().is_empty() && !starts_in_block)
        };
        let attach_to_pending = own_chunk && started && !buf.is_empty() && buf_pending(&buf);
        if own_chunk && started && !buf.is_empty() && !attach_to_pending {
            chunks.push((start, std::mem::take(&mut buf)));
            started = false;
            depth = 0;
        }
        if !started {
            start = i;
            started = true;
        }
        if !buf.is_empty() {
            buf.push('\n');
        }
        buf.push_str(line);
        let code = masked_lines.get(i).copied().unwrap_or(line);
        let mut last_top_semi: Option<usize> = None;
        // Attached comment/directive lines carry no statement code:
        // their parens/semicolons must not perturb the pending
        // statement's depth or completeness.
        if !own_chunk {
            for (i, c) in code.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    ';' if depth <= 0 => last_top_semi = Some(i + c.len_utf8()),
                    _ => {}
                }
            }
        }
        // Flush only at a statement end: a `;` followed by an unfinished
        // trailing fragment on the same line (`a = b; c =` / `… +`) is a
        // mid-statement point, not the chunk end — the following lines
        // complete that trailing statement (`a = b; c =\n d;`).
        let complete = match last_top_semi {
            None => false,
            Some(end) => {
                let trailing = code[end..].trim();
                !(trailing.ends_with([
                    '=', '+', '-', '*', '/', '%', '<', '>', '!', '&', '|', '?', ':', ',', '(',
                ]) || trailing.contains('='))
            }
        };
        if complete || (own_chunk && !attach_to_pending) {
            chunks.push((start, std::mem::take(&mut buf)));
            started = false;
            depth = 0;
        }
    }
    if started && !buf.is_empty() {
        chunks.push((start, buf));
    }
    chunks
}

/// Re-inserts any newlines a chunk conversion collapsed (the rebuilt
/// statement core joins tokens with single spaces) just before the
/// chunk's last `;`, so following chunks keep their original line
/// numbers in the output.
fn restore_newline_count(original: &str, converted: String) -> String {
    let missing = original
        .matches('\n')
        .count()
        .saturating_sub(converted.matches('\n').count());
    if missing == 0 {
        return converted;
    }
    let pad = "\n".repeat(missing);
    // Last `;` OUTSIDE comments: padding before a `;` inside a trailing
    // `//` comment ends the comment early, turning the comment tail
    // into code. Scan skipping `//…` (to the next newline) and
    // `/*…*/` regions; with no code `;` at all, pad at the very end.
    let bytes = converted.as_bytes();
    let mut last_semi: Option<usize> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"//") {
            match converted[i..].find('\n') {
                Some(nl) => i += nl + 1,
                None => break,
            }
        } else if bytes[i..].starts_with(b"/*") {
            match converted[i + 2..].find("*/") {
                Some(end) => i += 2 + end + 2,
                None => break,
            }
        } else {
            if bytes[i] == b';' {
                last_semi = Some(i);
            }
            i += 1;
        }
    }
    match last_semi {
        Some(at) => format!("{}{}{}", &converted[..at], pad, &converted[at..]),
        None => format!("{converted}{pad}"),
    }
}

pub fn apply_truncating_assignment_compatibility(src: &str) -> String {
    // Local declarations count too (`vec2 d; d = wideVec;` inside a function), not just
    // globals; the global parse below overlays (and wins for globals redeclared local).
    let mut widths: HashMap<String, usize> = declared_vector_widths(src)
        .into_iter()
        .filter(|(_, w)| *w >= 1)
        .collect();
    let array_dims = declared_array_names(src);
    // Scope-ambiguous names: declared at conflicting widths in
    // different scopes (`uniform vec4 v;` global, `vec2 v;` local).
    // `declared_vector_widths` DROPS such names entirely; the global
    // overlay below must not resurrect them at the global width, or
    // truncation in the shadowing scope sizes by the wrong width.
    // A name is ambiguous when a `<type> <name>` declaration anywhere
    // (outside struct bodies) carries a width different from another
    // declaration of the same name; spellings the main scan missed
    // entirely (no conflicting declaration) still overlay.
    let ambiguous_width_names: HashSet<String> = {
        let cleaned = strip_comments(src);
        let spans = struct_body_spans(&cleaned);
        let type_width = |ty: &str| match ty {
            "float" | "int" | "uint" | "bool" | "float1" | "int1" | "uint1" | "bool1" => Some(1),
            "vec2" | "float2" | "int2" | "uint2" | "bool2" | "ivec2" | "uvec2" | "bvec2" => Some(2),
            "vec3" | "float3" | "int3" | "uint3" | "bool3" | "ivec3" | "uvec3" | "bvec3" => Some(3),
            "vec4" | "float4" | "int4" | "uint4" | "bool4" | "ivec4" | "uvec4" | "bvec4" => Some(4),
            _ => None,
        };
        let bytes = cleaned.as_bytes();
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut ambiguous: HashSet<String> = HashSet::new();
        let mut i = 0usize;
        while i < bytes.len() {
            if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let Some(w) = type_width(&cleaned[start..i]) else {
                continue;
            };
            let mut j = i;
            while j < bytes.len() && (bytes[j].is_ascii_whitespace() || bytes[j] == b'*') {
                j += 1;
            }
            if j >= bytes.len() || !(bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
                continue;
            }
            let ns = j;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let name = &cleaned[ns..j];
            // A function declarator (`vec4 f(`) declares no variable.
            let mut k = j;
            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < bytes.len() && bytes[k] == b'(' {
                i = j;
                continue;
            }
            // Grouped continuators (`vec4 a, b;`, `vec4 a[2], b = …;`)
            // declare at this type's width too: the first-name-only scan
            // missed `b` entirely, so a global `vec4 a, b;` shadowed by a
            // local `vec2 b;` resurfaced the global width below. Walk
            // the declarator list (skipping array brackets and
            // initializers at depth 0) and record every continuator.
            let mut decl_names: Vec<(usize, usize)> = vec![(ns, j)];
            {
                let mut pos = j;
                'outer: loop {
                    let mut p = pos;
                    // Skip the current declarator's array suffixes and
                    // initializer up to its terminating top-level comma.
                    loop {
                        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        if p < bytes.len() && bytes[p] == b'[' {
                            let mut d = 0i32;
                            while p < bytes.len() {
                                match bytes[p] {
                                    b'[' => d += 1,
                                    b']' => {
                                        d -= 1;
                                        p += 1;
                                        if d <= 0 {
                                            break;
                                        }
                                        continue;
                                    }
                                    _ => {}
                                }
                                p += 1;
                            }
                            continue;
                        }
                        if p < bytes.len() && bytes[p] == b'=' {
                            p += 1;
                            let mut d = 0i32;
                            while p < bytes.len() {
                                match bytes[p] {
                                    b'(' | b'[' | b'{' => d += 1,
                                    b')' | b']' | b'}' => {
                                        if d <= 0 {
                                            break;
                                        }
                                        d -= 1;
                                    }
                                    b',' | b';' if d <= 0 => break,
                                    _ => {}
                                }
                                p += 1;
                            }
                        }
                        break;
                    }
                    if p >= bytes.len() || bytes[p] != b',' {
                        break;
                    }
                    p += 1;
                    while p < bytes.len() && (bytes[p].is_ascii_whitespace() || bytes[p] == b'*') {
                        p += 1;
                    }
                    if p >= bytes.len() || !(bytes[p].is_ascii_alphabetic() || bytes[p] == b'_') {
                        break;
                    }
                    let cns = p;
                    while p < bytes.len() && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_')
                    {
                        p += 1;
                    }
                    // A function declarator continuator declares no variable.
                    let mut k2 = p;
                    while k2 < bytes.len() && bytes[k2].is_ascii_whitespace() {
                        k2 += 1;
                    }
                    if k2 < bytes.len() && bytes[k2] == b'(' {
                        break 'outer;
                    }
                    decl_names.push((cns, p));
                    pos = p;
                }
            }
            for (cns, cne) in decl_names {
                if spans.iter().any(|&(a, b)| cns >= a && cns < b) {
                    continue;
                }
                let cname = &cleaned[cns..cne];
                match seen.entry(cname.to_string()) {
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(w);
                    }
                    std::collections::hash_map::Entry::Occupied(e) => {
                        if *e.get() != w {
                            ambiguous.insert(cname.to_string());
                        }
                    }
                }
            }
            let _ = name;
            i = j;
        }
        ambiguous
    };
    for (_start, chunk) in logical_line_chunks(src) {
        let line = chunk.as_str();
        let t = line.trim();
        let code = t.split("//").next().unwrap_or(t);
        // Whitespace-flexible detection via the shared varying parser
        // (`varying\tvec4  v_X;` — tabs/runs of spaces after the keyword),
        // with the same token split for `uniform`/`attribute`, which the
        // shared parser does not cover.
        let (width, rest) = if let Some((_, w, rest)) = parse_varying_decl(code) {
            (w, rest)
        } else {
            let mut toks = code.splitn(2, char::is_whitespace);
            let Some(kind) = toks.next() else { continue };
            if !matches!(kind, "uniform" | "attribute") {
                continue;
            }
            let Some(after_kind) = toks.next() else {
                continue;
            };
            let after_kind = after_kind.trim_start();
            let mut parts = after_kind.splitn(2, char::is_whitespace);
            let Some(ty) = parts.next() else { continue };
            let w = match ty {
                "float1" => 1,
                "vec2" | "float2" => 2,
                "vec3" | "float3" => 3,
                "vec4" | "float4" => 4,
                _ => continue,
            };
            (w, parts.next().unwrap_or(""))
        };
        // Grouped declarators (`varying vec4 a, b;`): every name gets the width (taking
        // only the first token recorded `a,` and dropped `b` entirely).
        let rest = rest.trim().trim_end_matches(';');
        for segment in split_top_level_commas(rest) {
            let Some(token) = segment.split_whitespace().next() else {
                continue;
            };
            let name = token
                .split(['[', '=', ';'])
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches(',');
            if is_ident(name) && !ambiguous_width_names.contains(name) {
                widths.insert(name.to_string(), width);
            }
        }
    }
    if widths.is_empty() {
        return src.to_string();
    }
    // Declared return widths (the round-11 widening table) for call RHS:
    // `vec2 d = getWide();` / `d = getWide();` truncate on the declared
    // return width even though the RHS is not a bare identifier.
    let fn_returns = declared_function_return_widths(src);
    let ident = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let mut out = String::with_capacity(src.len());
    for (_start, chunk) in logical_line_chunks(src) {
        let line = chunk.as_str();
        // Process statement segments, not just whole lines: a trailing comment
        // (`a = b; // note`) or a mid-line statement (`{ a = b; }`,
        // `if (c) a = b;`) must still truncate. The comment is split off first
        // and reattached verbatim; each `;`-terminated segment is examined at
        // its statement start (after the last `{`/`}` or an `else`).
        let (code_owned, comment) = strip_chunk_comments(line, false);
        let code = code_owned.as_str();
        let segments: Vec<&str> = split_semicolons_paren_depth(code);
        let last = segments.len().saturating_sub(1);
        let mut rewritten_line = String::with_capacity(line.len() + 8);
        for (i, segment) in segments.iter().enumerate() {
            if i > 0 {
                rewritten_line.push(';');
            }
            rewritten_line.push_str(segment);
            if i == last {
                continue;
            }
            // Statement boundary: after the last `{`/`}` or control-header
            // `)` *before* the assignment `=`. Searching the whole segment
            // would take a call RHS's own closing paren (`d = getPos()`)
            // as the boundary and lose the statement entirely.
            // Boundary/`=` search on the comment-masked twin (byte-length
            // preserving, so offsets index `segment`): parens/equals in a
            // block comment (`/* ) = */ v = …`) previously moved the
            // boundary or hid the real assignment entirely.
            let masked_segment = strip_comments(segment);
            let eq_search_end = {
                // Paren-aware: the first `=` may be a comparison inside a
                // control header (`if (a == b) v = …`, a `for` init), which
                // must not hide the real assignment after the header.
                let b = masked_segment.as_bytes();
                let mut depth = 0i32;
                let mut found = segment.len();
                for (i, &ch) in b.iter().enumerate() {
                    match ch {
                        b'(' | b'[' => depth += 1,
                        b')' | b']' => depth -= 1,
                        b'=' if depth <= 0 => {
                            let prev = masked_segment[..i].chars().next_back();
                            if b.get(i + 1) != Some(&b'=')
                                && !prev.is_some_and(|c| "=<>!".contains(c))
                            {
                                found = i;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                found
            };
            let boundary = masked_segment[..eq_search_end]
                .rfind(['{', '}', ')'])
                .map(|at| {
                    at + segment[at..]
                        .chars()
                        .next()
                        .map(char::len_utf8)
                        .unwrap_or(1)
                })
                .unwrap_or(0);
            let (prefix, stmt) = segment.split_at(boundary);
            let stmt_trimmed = stmt.trim_start();
            // Strip brace-less headers (`else`, `do`) and `case`/`default`
            // labels: `do d = w; while (…)` and `case 1: d = w;` truncate
            // like plain assignments (the `do` keyword previously read as
            // part of the LHS and the conversion was skipped).
            let mut stmt_core = stmt_trimmed;
            loop {
                let mut stripped = false;
                for kw in ["else", "do"] {
                    if let Some(after) = stmt_core.strip_prefix(kw) {
                        if after.is_empty() || after.starts_with(|c: char| c.is_whitespace()) {
                            stmt_core = after.trim_start();
                            stripped = true;
                            break;
                        }
                    }
                }
                if stripped {
                    continue;
                }
                let word_end = stmt_core
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(stmt_core.len());
                if matches!(&stmt_core[..word_end], "case" | "default") {
                    if let Some(colon) = stmt_core.find(':') {
                        stmt_core = stmt_core[colon + 1..].trim_start();
                        continue;
                    }
                }
                break;
            }
            // `=` search on the comment-masked core: an `=` inside a block
            // comment before the statement hid the real assignment.
            let masked_core = strip_comments(stmt_core);
            let Some(eq) = masked_core.find('=') else {
                continue;
            };
            // Plain `=` or a compound `+=`/`-=`/`*=`/`/=` (operator directly
            // before the `=`): not `==`, `>=`, `<=`, `!=`, … .
            let before_eq = masked_core[..eq].chars().next_back();
            let after_eq = masked_core[eq + 1..].chars().next();
            if after_eq == Some('=') {
                continue;
            }
            let (lhs_end, compound_op) = if matches!(before_eq, Some('+' | '-' | '*' | '/')) {
                (eq - 1, before_eq)
            } else if before_eq.is_some_and(|c| "=<>!%&|".contains(c)) {
                continue;
            } else {
                (eq, None)
            };
            let (lhs, rhs) = (masked_core[..lhs_end].trim(), masked_core[eq + 1..].trim());
            // Swizzled/indexed LHS count at their resulting width (`v.xy`,
            // `arr[0]`, `v[0]`), not just bare identifiers.
            let Some(lw) = truncating_lhs_width(lhs, &widths, &array_dims) else {
                continue;
            };
            // RHS width: a bare declared identifier's width, or a whole-RHS
            // call's declared return width (`d = getVec();`).
            let rw = if ident(rhs) {
                widths.get(rhs).copied()
            } else {
                let name_end = rhs
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rhs.len());
                let name = &rhs[..name_end];
                let rest = rhs[name_end..].trim_start();
                if !name.is_empty()
                    && is_ident(name)
                    && rest.starts_with('(')
                    && matching_close_after(rest.as_bytes(), 0, b'(', b')')
                        .is_some_and(|close| close == rest.len() - 1)
                {
                    fn_returns.get(name).copied()
                } else {
                    None
                }
            };
            let Some(rw) = rw else {
                continue;
            };
            if rw <= lw || lw > 4 {
                continue;
            }
            // Rebuild this segment: keep everything before the statement core.
            let keep = segment.len() - stmt_core.len();
            rewritten_line.truncate(rewritten_line.len() - segment.len());
            rewritten_line.push_str(&segment[..keep]);
            rewritten_line.push_str(&match compound_op {
                Some(op) => format!("{lhs} {op}= {rhs}.{}", &"xyzw"[..lw]),
                None => format!("{lhs} = {rhs}.{}", &"xyzw"[..lw]),
            });
            let _ = prefix;
        }
        rewritten_line.push_str(&comment);
        out.push_str(&restore_newline_count(&chunk, rewritten_line));
        out.push('\n');
    }
    out
}

/// HLSL converts scalars implicitly (`int hit = step(a, b);`, `uint i = x % 32;` with a float
/// `x`); GLSL (and naga) reject those stores. Wraps the initializer of single-declaration
/// `int` / `uint` / `float` / vector statements (which also covers scalar splats and truncation) in the matching constructor and turns `a % b` inside
/// them into `mod(float(a), float(b))`.
pub fn apply_scalar_conversion_compatibility(src: &str) -> String {
    // Names declared with an integer type anywhere in the shader: a `%`
    // with an integer-typed operand is integer modulo in GLSL too and must
    // keep its `%` (see `rewrite_modulo_typed`).
    let mut int_names = declared_integer_names(src);
    // Int-returning declared functions read as integer-typed call
    // operands for `%` retention (`getN(x) % 32` keeps its `%`).
    int_names.extend(declared_int_function_names(src));
    let widths = declared_vector_widths(src);
    let array_dims = declared_array_names(src);
    let types = declared_scalar_types(src);
    let fn_ranges = function_return_ranges(src);
    let fn_returns = declared_function_return_widths(src);
    let mut out = String::with_capacity(src.len() + 64);
    for (line_no, chunk) in logical_line_chunks(src) {
        let line = chunk.as_str();
        let decl_converted =
            convert_scalar_decl(line, &int_names, &widths, &array_dims, &fn_returns);
        // Declaration conversion is per-segment, so a line may carry both a
        // converted declaration and plain statements: run the plain pass on
        // the declaration-converted text instead of skipping it entirely.
        let working = decl_converted.as_deref().unwrap_or(line);
        let converted = convert_plain_scalar_statement(
            working,
            &types,
            &int_names,
            &widths,
            &array_dims,
            &fn_returns,
            &fn_ranges,
            line_no,
        )
        .or(decl_converted);
        let text = converted.unwrap_or_else(|| line.to_string());
        out.push_str(&restore_newline_count(&chunk, text));
        out.push('\n');
    }
    out
}

/// Declared scalar/vector type spellings by name (`x` → `"int"`, `c` →
/// `"vec3"`), statement- and parameter-scoped, grouped declarators
/// included. The plain-assignment conversion keys its target constructor
/// off this table; a name declared with conflicting types is dropped as
/// ambiguous (see the record helper below).
fn declared_scalar_types(src: &str) -> HashMap<String, String> {
    let is_scalar_ty = |ty: &str| {
        matches!(
            ty,
            "uint"
                | "int"
                | "float"
                | "vec2"
                | "vec3"
                | "vec4"
                | "float2"
                | "float1"
                | "float3"
                | "float4"
                | "int2"
                | "int1"
                | "int3"
                | "int4"
                | "uint2"
                | "uint1"
                | "uint3"
                | "uint4"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
        )
    };
    let clean_name = |raw: &str| -> String {
        raw.split(['[', '=', '('])
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches(',')
            .to_string()
    };
    // A name declared with two different types anywhere in the file
    // (shadowing across functions is common: `c`, `x`, `result`) is
    // ambiguous and dropped: wrapping a plain assignment to it in the
    // wrong family's constructor breaks a store that was valid as-is
    // (e.g. `float(...)` into a `vec3` parameter in a blending helper).
    let mut types: HashMap<String, Option<String>> = HashMap::new();
    let mut record_type = |types: &mut HashMap<String, Option<String>>,
                           name: String,
                           ty: String| match types.entry(name) {
        std::collections::hash_map::Entry::Vacant(e) => {
            e.insert(Some(ty));
        }
        std::collections::hash_map::Entry::Occupied(mut e) => {
            if e.get().as_deref() != Some(ty.as_str()) {
                *e.get_mut() = None;
            }
        }
    };
    let joined_code = joined_declaration_code(src);
    // Struct fields are not variables (mirroring `declared_vector_widths`):
    // a field `vec4 c;` must not record (or conflict-cancel) a real `c`.
    let struct_spans = struct_body_spans(&joined_code);
    let in_struct_body = |pos: usize| struct_spans.iter().any(|&(a, b)| pos >= a && pos < b);
    let mut seg_offset = 0usize;
    for segment in joined_code.split([';', '{', '}']) {
        let cur_seg_start = seg_offset;
        seg_offset += segment.len() + 1;
        let first_pos = cur_seg_start + (segment.len() - segment.trim_start().len());
        if in_struct_body(first_pos) {
            continue;
        }
        // Label prefixes (`case 1:` / `default:`) stripped so a labelled
        // declaration's type token is read, not the label.
        let rest = strip_qualifier_words(
            crate::shader_compat::strip_braceless_prefix(segment.trim()),
            &[
                "const",
                "static",
                "varying",
                "uniform",
                "attribute",
                "in",
                "out",
                "inout",
                "highp",
                "mediump",
                "lowp",
                "flat",
                "smooth",
                "centroid",
                "noperspective",
                "sample",
                "invariant",
            ],
        );
        let mut parts = rest.splitn(2, char::is_whitespace);
        let (Some(ty), Some(declarators)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !is_scalar_ty(ty) {
            continue;
        }
        for declarator in split_top_level_commas(declarators) {
            let head = declarator.split('=').next().unwrap_or(declarator);
            if head.contains('(') {
                continue;
            }
            let name = clean_name(declarator);
            if is_ident(&name) {
                record_type(&mut types, name, ty.to_string());
            }
        }
    }
    // Function parameters and `for`-init locals (parenthesised lists),
    // grouped continuators inheriting the previous declarator's type.
    {
        let code = joined_code.as_str();
        let bytes = code.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'(' || in_struct_body(i) {
                i += 1;
                continue;
            }
            let mut depth = 0i32;
            let mut close = None;
            for (j, &b) in bytes.iter().enumerate().skip(i) {
                match b {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(close) = close else { break };
            let mut inherited: Option<String> = None;
            for segment in split_top_level_commas(&code[i + 1..close]) {
                for (clause_idx, clause) in segment.split(';').enumerate() {
                    if clause_idx > 0 {
                        inherited = None;
                    }
                    let rest = strip_qualifier_words(
                        clause.trim(),
                        &[
                            "const",
                            "static",
                            "in",
                            "out",
                            "inout",
                            "highp",
                            "mediump",
                            "lowp",
                            "flat",
                            "smooth",
                            "centroid",
                            "noperspective",
                            "sample",
                            "invariant",
                        ],
                    );
                    let mut toks = rest.split_whitespace();
                    let Some(first) = toks.next() else {
                        continue;
                    };
                    if is_scalar_ty(first) {
                        if let Some(name_tok) = toks.next() {
                            let name = clean_name(name_tok);
                            if is_ident(&name) {
                                record_type(&mut types, name, first.to_string());
                            }
                        }
                        inherited = Some(first.to_string());
                    } else if let Some(ty) = &inherited {
                        let name = clean_name(first);
                        if is_ident(&name) && !first.contains('(') {
                            record_type(&mut types, name, ty.clone());
                        }
                    }
                }
            }
            i += 1;
        }
    }
    types
        .into_iter()
        .filter_map(|(name, ty)| ty.map(|ty| (name, ty)))
        .collect()
}

/// `(start_line, start_col, end_line, end_col, return_type)` inclusive
/// brace ranges (1-based lines, 0-based byte columns within the line) of
/// every function *definition* in `src` whose return type is a
/// scalar/vector spelling the plain conversion wraps. Prototypes have no
/// body and no range. Used to target-type `return` statements by their
/// enclosing function; columns matter because two function definitions
/// can share one physical line, where a line-only range (searched in
/// reverse) attributes the first function's `return` to the second.
fn function_return_ranges(src: &str) -> Vec<(usize, usize, usize, usize, String)> {
    let is_scalar_ty = |ty: &str| {
        matches!(
            ty,
            "uint"
                | "int"
                | "float"
                | "vec2"
                | "vec3"
                | "vec4"
                | "float2"
                | "float1"
                | "float3"
                | "float4"
                | "int2"
                | "int1"
                | "int3"
                | "int4"
                | "uint2"
                | "uint1"
                | "uint3"
                | "uint4"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
        )
    };
    let cleaned: String = strip_comments(src);
    let line_of = |offset: usize| cleaned[..offset.min(cleaned.len())].matches('\n').count() + 1;
    let col_of = |offset: usize| {
        let o = offset.min(cleaned.len());
        cleaned[..o].rfind('\n').map_or(o, |nl| o - nl - 1)
    };
    let bytes = cleaned.as_bytes();
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut ranges = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'(' {
            i += 1;
            continue;
        }
        let mut end = i;
        while end > 0 && bytes[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        let mut start = end;
        while start > 0 && is_id(bytes[start - 1]) {
            start -= 1;
        }
        let name = &cleaned[start..end];
        if name.is_empty() || matches!(name, "if" | "while" | "for" | "switch" | "return") {
            i += 1;
            continue;
        }
        let mut ty_end = start;
        while ty_end > 0 && bytes[ty_end - 1].is_ascii_whitespace() {
            ty_end -= 1;
        }
        let mut ty_start = ty_end;
        while ty_start > 0 && is_id(bytes[ty_start - 1]) {
            ty_start -= 1;
        }
        // Qualifiers before the return type (`static`, precision) are
        // skipped by walking back over qualifier words too.
        loop {
            let tok = &cleaned[ty_start..ty_end];
            if matches!(
                tok,
                "static" | "highp" | "mediump" | "lowp" | "const" | "flat" | "smooth"
            ) && ty_start > 0
            {
                let mut e = ty_start;
                while e > 0 && bytes[e - 1].is_ascii_whitespace() {
                    e -= 1;
                }
                let mut s = e;
                while s > 0 && is_id(bytes[s - 1]) {
                    s -= 1;
                }
                if s == e {
                    break;
                }
                ty_start = s;
                ty_end = e;
            } else {
                break;
            }
        }
        let ty = &cleaned[ty_start..ty_end];
        if !is_scalar_ty(ty)
            || (ty_start > 0 && (bytes[ty_start - 1] == b'.' || is_id(bytes[ty_start - 1])))
        {
            i += 1;
            continue;
        }
        let Some(close) = matching_close_after(bytes, i, b'(', b')') else {
            i += 1;
            continue;
        };
        let mut after = close + 1;
        while after < bytes.len() && bytes[after].is_ascii_whitespace() {
            after += 1;
        }
        if after >= bytes.len() || bytes[after] != b'{' {
            i += 1;
            continue;
        }
        let mut depth = 0i32;
        let mut close_brace = None;
        for (j, &b) in bytes.iter().enumerate().skip(after) {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        close_brace = Some(j);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close_brace) = close_brace else {
            i += 1;
            continue;
        };
        ranges.push((
            line_of(after),
            col_of(after),
            line_of(close_brace),
            col_of(close_brace),
            ty.to_string(),
        ));
        i = close_brace + 1;
    }
    ranges
}

/// Target-typed conversion for plain assignments (`x = rhs;`, typed by
/// `x`'s declared type) and `return rhs;` statements (typed by the enclosing
/// function's return type): the declaration-initializer conversion in
/// [`convert_scalar_decl`] never saw these, so `int x; x = step(a, b);` and
/// `int f() { return step(a, b); }` kept the HLSL implicit conversions GLSL
/// rejects. Segments are processed independently so a mid-line statement
/// (`{ x = …; }`, `if (c) x = …`) converts too; declarations are left to
/// [`convert_scalar_decl`].
fn convert_plain_scalar_statement(
    line: &str,
    types: &HashMap<String, String>,
    int_names: &HashSet<String>,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
    fn_ranges: &[(usize, usize, usize, usize, String)],
    chunk_start_line: usize,
) -> Option<String> {
    let (stripped_owned, comment) = strip_chunk_comments(line, true);
    let code = stripped_owned.as_str();
    let code_owned = convert_for_init_plain(code, types, int_names, widths, array_dims, fn_returns);
    let for_init_changed = code_owned != code;
    let code = code_owned.as_str();
    // Type family (0 float, 1 int, 2 uint, 3 bool) of a type spelling.
    fn ty_family(ty: &str) -> u8 {
        if ty.starts_with("ivec") || ty.starts_with("int") {
            1
        } else if ty.starts_with("uvec") || ty.starts_with("uint") {
            2
        } else if ty.starts_with("bvec") || ty.starts_with("bool") {
            3
        } else {
            0
        }
    }
    // Declared type of a plain-assignment LHS, resolving member/indexed
    // targets through their base declaration (`c.x` of a `vec3` is a
    // float, `arr[i]` of an `int[4]` is an int, `arr[0].xy` of a
    // `vec4[4]` is a vec2): the bare-identifier lookup alone missed every
    // member/indexed store, leaving its HLSL implicit conversion in place.
    fn resolve_lhs_type(
        lhs: &str,
        types: &HashMap<String, String>,
        array_dims: &HashMap<String, usize>,
    ) -> Option<String> {
        let lhs = lhs.trim();
        let base_end = lhs
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(lhs.len());
        let base = &lhs[..base_end];
        if base.is_empty()
            || !base
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            return None;
        }
        let base_ty = types.get(base)?.clone();
        if base_end == lhs.len() {
            return Some(base_ty);
        }
        let fam = if base_ty.starts_with("ivec") || base_ty.starts_with("int") {
            "int"
        } else if base_ty.starts_with("uvec") || base_ty.starts_with("uint") {
            "uint"
        } else {
            "float"
        };
        let mut cur_width = base_ty
            .chars()
            .last()
            .and_then(|c| c.to_digit(10))
            .filter(|d| (2..=4).contains(d))
            .unwrap_or(1) as usize;
        let mut dims_left: Option<usize> = array_dims.get(base).copied();
        let mut rest = &lhs[base_end..];
        while !rest.trim().is_empty() {
            rest = rest.trim_start();
            if let Some(sw) = rest.strip_prefix('.') {
                let run = sw.chars().take_while(|c| "xyzwrgba".contains(*c)).count();
                if run == 0 || run > cur_width {
                    return None;
                }
                cur_width = run;
                rest = &sw[run..];
            } else if rest.starts_with('[') {
                let close = matching_close_after(rest.as_bytes(), 0, b'[', b']')?;
                rest = &rest[close + 1..];
                match dims_left {
                    Some(0) => {
                        if cur_width == 1 {
                            return None;
                        }
                        cur_width = 1;
                        dims_left = None;
                    }
                    Some(d) => dims_left = Some(d - 1),
                    None => {
                        if cur_width == 1 {
                            return None;
                        }
                        cur_width = 1;
                    }
                }
            } else {
                return None;
            }
        }
        Some(match (fam, cur_width) {
            (_, 1) => fam.to_string(),
            ("int", w) => format!("ivec{w}"),
            ("uint", w) => format!("uvec{w}"),
            (_, w) => format!("vec{w}"),
        })
    }
    // Family of the RHS when it is statically obvious: a numeric literal, a
    // whole-RHS constructor call, or a bare/member/indexed identifier whose
    // declared type is known. Calls and compound expressions are unknown.
    fn rhs_expr_family(rhs: &str, types: &HashMap<String, String>) -> Option<u8> {
        let mut s = rhs.trim();
        loop {
            s = s.trim();
            if let Some(rest) = s.strip_prefix('-').or_else(|| s.strip_prefix('+')) {
                s = rest;
                continue;
            }
            if s.starts_with('(') {
                if let Some(close) = matching_close_after(s.as_bytes(), 0, b'(', b')') {
                    if close == s.len() - 1 {
                        s = s[1..close].trim();
                        continue;
                    }
                }
            }
            break;
        }
        if is_numeric_literal(s) {
            if s.ends_with(['u', 'U']) {
                return Some(2);
            }
            if s.contains(['.', 'e', 'E']) {
                return Some(0);
            }
            return Some(1);
        }
        let name_end = s
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(s.len());
        let name = &s[..name_end];
        if name.is_empty() || !is_ident(name) {
            return None;
        }
        let rest = s[name_end..].trim_start();
        if rest.starts_with('(') {
            let is_ctor = matches!(
                name,
                "float"
                    | "int"
                    | "uint"
                    | "bool"
                    | "vec2"
                    | "vec3"
                    | "vec4"
                    | "ivec2"
                    | "ivec3"
                    | "ivec4"
                    | "uvec2"
                    | "uvec3"
                    | "uvec4"
                    | "bvec2"
                    | "bvec3"
                    | "bvec4"
                    | "float2"
                    | "float1"
                    | "float3"
                    | "float4"
                    | "int2"
                    | "int1"
                    | "int3"
                    | "int4"
                    | "uint2"
                    | "uint1"
                    | "uint3"
                    | "uint4"
                    | "bool2"
                    | "bool1"
                    | "bool3"
                    | "bool4"
            ) || name.starts_with("CAST");
            if is_ctor
                && matching_close_after(rest.as_bytes(), 0, b'(', b')')
                    .is_some_and(|close| close == rest.len() - 1)
            {
                return Some(if name.starts_with("CAST") {
                    0
                } else {
                    ty_family(name)
                });
            }
            return None;
        }
        types.get(name).map(|ty| ty_family(ty))
    }
    let wrap_rhs = |rhs: &str, ty: &str| -> Option<String> {
        let rhs = rhs.trim();
        if rhs.is_empty() || rhs.contains(['{', '}']) || rhs.starts_with('=') {
            return None;
        }
        let (mut depth, mut balanced) = (0i32, true);
        for c in rhs.chars() {
            match c {
                '(' | '[' => depth += 1,
                ')' | ']' => {
                    depth -= 1;
                    if depth < 0 {
                        balanced = false;
                    }
                }
                _ => {}
            }
        }
        if !balanced || depth != 0 {
            return None;
        }
        let rewritten =
            rewrite_modulo_typed_dims_fn(rhs, int_names, widths, array_dims, fn_returns);
        // Already target-typed: a whole-RHS call of the target constructor,
        // or an RHS whose known width already equals the target width
        // (a bare/swizzled/indexed identifier, a literal, a same-width
        // binary operand, or a call with a declared same-width return) —
        // wrapping those is redundant (and would e.g. turn a truncating
        // pass's `v = wideVec.xy;` into `v = vec2(wideVec.xy);`).
        let target_width = ty
            .chars()
            .last()
            .and_then(|c| c.to_digit(10))
            .filter(|d| (2..=4).contains(d))
            .unwrap_or(1) as usize;
        let call_width = {
            let name_end = rhs
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rhs.len());
            let name = &rhs[..name_end];
            let rest = rhs[name_end..].trim_start();
            if !name.is_empty()
                && is_ident(name)
                && rest.starts_with('(')
                && matching_close_after(rest.as_bytes(), 0, b'(', b')')
                    .is_some_and(|close| close == rest.len() - 1)
            {
                fn_returns.get(name).copied()
            } else {
                None
            }
        };
        let rhs_width =
            modulo_operand_width_typed_fn(rhs, widths, array_dims, fn_returns).or(call_width);
        // Equal width alone is not already-target-typed across families:
        // an `ivec3` RHS stored into a `vec3` (or an int literal into a
        // float, a float vector into an int vector) still needs the target
        // constructor. Unknown family (calls, compound expressions) wraps.
        let rhs_family = rhs_expr_family(rhs, types);
        if init_is_wrapped(rhs, ty)
            || (rhs_width == Some(target_width) && rhs_family == Some(ty_family(ty)))
        {
            Some(rewritten)
        } else {
            Some(format!("{ty}({rewritten})"))
        }
    };
    let segments: Vec<&str> = split_semicolons_paren_depth(code);
    let last = segments.len().saturating_sub(1);
    let mut changed = for_init_changed;
    let mut seg_start_line0 = chunk_start_line;
    let mut seg_start_col = 0usize;
    let mut out_segments: Vec<String> = Vec::with_capacity(segments.len());
    for (idx, segment) in segments.iter().enumerate() {
        if idx == last {
            out_segments.push(segment.to_string());
            continue;
        }
        // Boundary on the comment-masked twin (byte-length preserving):
        // a brace inside a block comment (`/* { */ x = …`) previously
        // became the statement boundary and hid the assignment.
        let masked_segment = strip_comments(segment);
        let boundary = masked_segment
            .rfind(['{', '}'])
            .map(|at| {
                at + segment[at..]
                    .chars()
                    .next()
                    .map(char::len_utf8)
                    .unwrap_or(1)
            })
            .unwrap_or(0);
        let stmt = &segment[boundary..];
        let stripped = crate::shader_compat::strip_braceless_prefix(stmt);
        // `case <expr>:` / `default:` labels are statements too: strip the
        // label (through its top-level `:`) or the label text becomes the
        // LHS (`case 0: x`) and the conversion below never fires. The
        // stripped slice already advances past the label, so the
        // `core_start` computation below (segment prefix length) and the
        // verbatim re-emission of `segment[..core_start]` keep the label.
        let stripped = {
            let word_end = stripped
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(stripped.len());
            if matches!(&stripped[..word_end], "case" | "default") {
                let bytes = stripped.as_bytes();
                let (mut depth, mut colon) = (0i32, None);
                for (i, &b) in bytes.iter().enumerate().skip(word_end) {
                    match b {
                        b'(' | b'[' | b'{' => depth += 1,
                        b')' | b']' | b'}' => depth -= 1,
                        b':' if depth <= 0 => {
                            colon = Some(i + 1);
                            break;
                        }
                        _ => {}
                    }
                }
                match colon {
                    Some(end) => {
                        let rest = &stripped[end..];
                        let skip = rest.len() - rest.trim_start().len();
                        &stripped[end + skip..]
                    }
                    None => stripped,
                }
            } else {
                stripped
            }
        };
        let core_start = boundary + (stmt.len() - stripped.len());
        let core = stripped.trim();
        // Return type for THIS segment's statement: a joined chunk can
        // span a function boundary (previous function's tail + next
        // function's header + first statement), so the chunk-start line
        // would attribute the wrong function's return type.
        let core_line0 = seg_start_line0 + segment[..core_start].matches('\n').count();
        let core_col = match segment[..core_start].rfind('\n') {
            Some(nl) => core_start - nl - 1,
            None => seg_start_col + core_start,
        };
        let core_line1 = core_line0 + 1;
        let return_ty = fn_ranges
            .iter()
            .find(|(sl, sc, el, ec, _)| {
                (*sl, *sc) <= (core_line1, core_col) && (core_line1, core_col) <= (*el, *ec)
            })
            .map(|(_, _, _, _, ty)| ty.as_str());
        // Per-segment conversion: an unconvertible segment (unknown target
        // type, no return type, ambiguous RHS) keeps its original text and
        // must never abandon conversions already made on earlier segments.
        // Comment-masked core for the return/`=` searches below
        // (byte-length preserving, so offsets index `core`): an `=` or
        // bracket inside a block comment previously hid the real
        // assignment or read as the LHS. Trimmed on the MASKED text:
        // a leading block comment (`/*c*/ return …`) masks to spaces,
        // so the raw `starts_with("return")` missed the statement.
        let masked_owned = strip_comments(core);
        let masked_core = masked_owned.trim_start();
        let replacement: Option<String> = (|| -> Option<String> {
            if masked_core.starts_with("return")
                && masked_core[6..]
                    .chars()
                    .next()
                    .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
            {
                let ty = return_ty?;
                let wrapped = wrap_rhs(&masked_core[6..], ty)?;
                return Some(format!("return {wrapped}"));
            }
            // Plain `=` or compound `+=`/`-=`/`*=`/`/=`/`%=` at bracket
            // depth 0 only (not `==`/`>=`/…).
            let bytes = masked_core.as_bytes();
            let (mut depth, mut eq_at, mut compound_op) = (0i32, None, None);
            for (i, &b) in bytes.iter().enumerate() {
                match b {
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => depth -= 1,
                    b'=' if depth <= 0 => {
                        let next = bytes.get(i + 1).copied();
                        if next == Some(b'=') {
                            continue;
                        }
                        // Compound operator directly before the `=`.
                        let prev_adj = masked_core[..i].chars().next_back();
                        if matches!(prev_adj, Some('+' | '-' | '*' | '/' | '%')) {
                            eq_at = Some(i);
                            compound_op = prev_adj;
                            break;
                        }
                        let prev = masked_core[..i].trim_end().chars().next_back();
                        if !prev.is_some_and(|c| "=<>!+-*/%&|".contains(c)) {
                            eq_at = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let eq = eq_at?;
            let lhs_end = if compound_op.is_some() { eq - 1 } else { eq };
            let lhs = masked_core[..lhs_end].trim();
            let lhs_ty = resolve_lhs_type(lhs, types, array_dims)?;
            let ty = lhs_ty.as_str();
            // `%=` has no GLSL float form: rewrite it through the modulo
            // path as `lhs = mod(lhs, rhs)` (integer `%=` keeps its `%`
            // via the typed modulo rewrite inside `wrap_rhs`).
            if compound_op == Some('%') {
                let synthetic = format!("{lhs} % {}", masked_core[eq + 1..].trim());
                let wrapped = wrap_rhs(&synthetic, ty)?;
                return Some(format!("{lhs} = {wrapped}"));
            }
            let wrapped = wrap_rhs(&masked_core[eq + 1..], ty)?;
            Some(match compound_op {
                Some(op) => format!("{lhs} {op}= {wrapped}"),
                None => format!("{lhs} = {wrapped}"),
            })
        })();
        match replacement {
            Some(text) => {
                changed = true;
                out_segments.push(format!("{}{}", &segment[..core_start], text));
            }
            None => out_segments.push(segment.to_string()),
        }
        seg_start_line0 += segment.matches('\n').count();
        seg_start_col = match segment.rfind('\n') {
            // Next segment follows this segment's `;` on its last line.
            Some(nl) => segment.len() - nl,
            None => seg_start_col + segment.len() + 1,
        };
    }
    if !changed {
        return None;
    }
    Some(format!("{}{}", out_segments.join(";"), comment))
}

/// Splits on semicolons that are not nested in `()` or `[]`: a `for`
/// header's clause separators sit inside its parens and must not fragment
/// the statement (the old plain `split(';')` broke for-init declarations
/// and the body statement after the header into unconvertible pieces).
fn split_semicolons_paren_depth(s: &str) -> Vec<&str> {
    // Depth on the comment-masked twin (byte-length preserving, so
    // indices line up with `s`): parens/brackets/semicolons inside
    // `/* … */` (or `//`) comments are comment text, not structure.
    let masked = strip_comments(s);
    let mut parts = Vec::new();
    let (mut paren, mut bracket, mut start) = (0i32, 0i32, 0usize);
    for (i, c) in masked.char_indices() {
        match c {
            '(' => paren += 1,
            ')' => paren -= 1,
            '[' => bracket += 1,
            ']' => bracket -= 1,
            ';' if paren <= 0 && bracket <= 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Splits on commas that are not nested in `()`, `[]` or `{}`.
fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, c) in s.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A name safe to emit after `#define`: an identifier that does not start with a digit.
/// (Combo names arrive from shader metadata, so they are untrusted input here.)
fn is_valid_define_name(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether `init` is exactly one `ty(...)` conversion call.
fn init_is_wrapped(init: &str, ty: &str) -> bool {
    if !init.starts_with(&format!("{ty}(")) {
        return false;
    }
    let mut d = 0i32;
    for (i, c) in init.char_indices() {
        match c {
            '(' => d += 1,
            ')' => {
                d -= 1;
                if d == 0 {
                    return i + 1 == init.len();
                }
            }
            _ => {}
        }
    }
    false
}

/// Locates the init clause of the next `for (init; cond; incr)` header at
/// or after `from`: `(open_paren, init_semicolon, close_paren)` byte
/// indices. Headers without an init `;` are skipped.
fn find_for_init(code: &str, from: usize) -> Option<(usize, usize, usize)> {
    // Search the comment-masked twin (byte-length preserving, so the
    // returned indices slice `code` directly): a `for`/`(`/`;` inside a
    // comment (or a fake header in a block comment) must not read as a
    // real loop header or truncate the init clause at a commented `;`.
    let masked = strip_comments(code);
    let mut search = from;
    while let Some(rel) = masked[search..].find("for") {
        let kw = search + rel;
        let before_ok = masked[..kw]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        let after = &masked[kw + 3..];
        let valid = before_ok
            && after
                .find('(')
                .is_some_and(|pr| after[..pr].trim().is_empty());
        if !valid {
            search = kw + 3;
            continue;
        }
        let open = kw + 3 + after.find('(').unwrap_or(0);
        let Some(close) = matching_close_after(masked.as_bytes(), open, b'(', b')') else {
            return None;
        };
        let bytes = masked.as_bytes();
        let (mut depth, mut semi) = (0i32, None);
        for i in open + 1..close {
            match bytes[i] {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b';' if depth <= 0 => {
                    semi = Some(i);
                    break;
                }
                _ => {}
            }
        }
        match semi {
            Some(semi) => return Some((open, semi, close)),
            None => search = open + 1,
        }
    }
    None
}

/// Converts `for`-init declarations (`for (int i = step(a, b); …)`): the
/// init clause sits inside the header parens, where the segment-based
/// declaration pass (which strips the whole `for (…)` header as a
/// brace-less prefix) never sees it as a declaration.
fn convert_for_init_decls(
    code: &str,
    int_names: &HashSet<String>,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
) -> String {
    let mut result = code.to_string();
    let mut search = 0usize;
    while let Some((open, semi, _close)) = find_for_init(&result, search) {
        let init = &result[open + 1..semi];
        let core_start = open + 1 + (init.len() - init.trim_start().len());
        let core = init.trim();
        let core_end = core_start + core.len();
        let converted = {
            let core = init.trim();
            if core.is_empty() {
                None
            } else {
                convert_one_scalar_decl(core, int_names, widths, array_dims, fn_returns)
            }
        };
        match converted {
            Some(converted) => {
                let converted_len = converted.len();
                result = format!(
                    "{}{}{}",
                    &result[..core_start],
                    converted,
                    &result[core_end..]
                );
                search = core_start + converted_len;
            }
            None => search = semi + 1,
        }
    }
    result
}

/// Converts `for`-init plain assignments (`for (i = step(a, b); …)`): the
/// init clause is a plain statement inside the header parens, removed
/// wholesale by the brace-less-prefix strip in the segment pass.
fn convert_for_init_plain(
    code: &str,
    types: &HashMap<String, String>,
    int_names: &HashSet<String>,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
) -> String {
    let mut result = code.to_string();
    let mut search = 0usize;
    while let Some((open, semi, _close)) = find_for_init(&result, search) {
        let init = &result[open + 1..semi];
        let core_start = open + 1 + (init.len() - init.trim_start().len());
        let core_end = core_start + init.trim().len();
        let converted = {
            let core = init.trim();
            if core.is_empty() {
                None
            } else {
                convert_plain_scalar_statement(
                    &format!("{core};"),
                    types,
                    int_names,
                    widths,
                    array_dims,
                    fn_returns,
                    &[],
                    0,
                )
                .map(|text| text.trim_end_matches(';').trim_end().to_string())
            }
        };
        match converted {
            Some(converted) => {
                let converted_len = converted.len();
                result = format!(
                    "{}{}{}",
                    &result[..core_start],
                    converted,
                    &result[core_end..]
                );
                search = core_start + converted_len;
            }
            None => search = semi + 1,
        }
    }
    result
}

fn convert_scalar_decl(
    line: &str,
    int_names: &HashSet<String>,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
) -> Option<String> {
    // A trailing `// comment` is stripped before the semicolon matching (and
    // reattached verbatim): `float x = f(y); // note` is still a single
    // declaration, and a `;` inside the comment must not count.
    let (stripped_owned, comment) = strip_chunk_comments(line, true);
    let code = stripped_owned.as_str();
    let code_owned = convert_for_init_decls(code, int_names, widths, array_dims, fn_returns);
    let for_init_changed = code_owned != code;
    let code = code_owned.as_str();
    // Per-segment conversion (like the plain-statement pass): a declaration
    // need not lead the line or be its only statement — `{ float d = f(x); }`,
    // `x = 1.0; float d = f(y);` and `float d = f(x); d = pow(d, .1);` all
    // convert their declaration segment(s); other segments stay verbatim.
    let segments: Vec<&str> = split_semicolons_paren_depth(code);
    let last = segments.len().saturating_sub(1);
    let mut changed = for_init_changed;
    let mut out_segments: Vec<String> = Vec::with_capacity(segments.len());
    for (idx, segment) in segments.iter().enumerate() {
        if idx == last {
            out_segments.push(segment.to_string());
            continue;
        }
        // Boundary on the comment-masked twin (byte-length preserving):
        // a brace inside a block comment (`/* { */ x = …`) previously
        // became the statement boundary and hid the assignment.
        let masked_segment = strip_comments(segment);
        let boundary = masked_segment
            .rfind(['{', '}'])
            .map(|at| {
                at + segment[at..]
                    .chars()
                    .next()
                    .map(char::len_utf8)
                    .unwrap_or(1)
            })
            .unwrap_or(0);
        let stmt = &segment[boundary..];
        let stripped = crate::shader_compat::strip_braceless_prefix(stmt);
        let core_start = boundary + (stmt.len() - stripped.len());
        let core = stripped.trim();
        match convert_one_scalar_decl(core, int_names, widths, array_dims, fn_returns) {
            Some(text) => {
                changed = true;
                out_segments.push(format!("{}{}", &segment[..core_start], text));
            }
            None => out_segments.push(segment.to_string()),
        }
    }
    if !changed {
        return None;
    }
    let joined = out_segments.join(";");
    if comment.is_empty() {
        Some(joined)
    } else {
        Some(format!("{}{}", joined.trim_end(), comment))
    }
}

/// `s` with any leading `//` / `/* … */` comments removed (repeated,
/// whitespace between them allowed): declaration-head scans must read
/// the first real token, not a leading comment (`/*x*/ float a = …`
/// previously read `/*x*/` as the type and missed the declaration).
fn strip_leading_comments(mut s: &str) -> &str {
    loop {
        let t = s.trim_start();
        if let Some(rest) = t.strip_prefix("/*") {
            match rest.find("*/") {
                Some(end) => {
                    s = &rest[end + 2..];
                    continue;
                }
                None => return t,
            }
        }
        if let Some(rest) = t.strip_prefix("//") {
            match rest.find('\n') {
                Some(end) => {
                    s = &rest[end + 1..];
                    continue;
                }
                None => return "",
            }
        }
        return t;
    }
}

/// Converts one declaration statement core (no trailing `;`, no comment):
/// `<qualifiers> <type> <declarators>`.
fn convert_one_scalar_decl(
    t: &str,
    int_names: &HashSet<String>,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
) -> Option<String> {
    // Tokenise the comment-masked twin first (block comments blanked to
    // spaces, byte length and string literals preserved): an unspaced
    // block comment is a token separator everywhere in the declaration
    // head — `float/*c*/x = …`, `const/*c*/float x`, and the declarator
    // name in `x/*c*/= …` (the `name_raw` `is_ident` check below) — and
    // whitespace splitting on the raw text glued such tokens together.
    let masked_owned = strip_comments(t);
    let t = masked_owned.as_str();
    // Leading qualifiers (`const`/`highp`/`mediump`/`lowp`, any order) are
    // preserved verbatim and skipped: `const float x = …` and
    // `highp vec3 c = …` are the same declaration shape as the plain form
    // (previously the qualifier itself read as the type token and the
    // declaration was missed entirely).
    let mut rest = t;
    let mut qualifiers: Vec<&str> = Vec::new();
    loop {
        rest = strip_leading_comments(rest);
        let Some(first) = rest.split_whitespace().next() else {
            return None;
        };
        if matches!(first, "const" | "static" | "highp" | "mediump" | "lowp")
            && rest.len() > first.len()
        {
            qualifiers.push(first);
            rest = rest[first.len()..].trim_start();
        } else {
            break;
        }
    }
    // Whitespace-flexible type separator: a tab or a run of spaces after
    // the type (`float\tx = …`, `float  x = …`) is the same declaration as
    // the single-space form.
    let ty = rest.split_whitespace().next()?;
    if !matches!(
        ty,
        "uint"
            | "int"
            | "float"
            | "vec2"
            | "vec3"
            | "vec4"
            | "float2"
            | "float1"
            | "float3"
            | "float4"
            | "int2"
            | "int1"
            | "int3"
            | "int4"
            | "uint2"
            | "uint1"
            | "uint3"
            | "uint4"
            | "ivec2"
            | "ivec3"
            | "ivec4"
            | "uvec2"
            | "uvec3"
            | "uvec4"
    ) || rest.len() == ty.len()
    {
        return None;
    }
    // The segment is a single declaration by construction (the caller split
    // on `;` and stripped any leading boundary/control header).
    let after_ty = strip_leading_comments(rest.strip_prefix(ty)?);
    let declarators = split_top_level_commas(after_ty);
    if declarators.len() == 1 && !declarators[0].contains('=') {
        return None;
    }
    let mut out_declarators: Vec<String> = Vec::with_capacity(declarators.len());
    for part in declarators {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        match part.split_once('=') {
            Some((name_raw, init_raw)) => {
                if init_raw.trim_start().starts_with('=') {
                    return None;
                }
                let name = name_raw.trim();
                if !is_ident(name) {
                    return None;
                }
                let init = init_raw.trim();
                // Braced initialisers (`vec3 c = {1.0, 2.0, 3.0};`) are not constructor calls.
                if init.is_empty() || init.contains(['{', '}']) {
                    return None;
                }
                let (mut depth, mut balanced) = (0i32, true);
                for c in init.chars() {
                    match c {
                        '(' | '[' => depth += 1,
                        ')' | ']' => {
                            depth -= 1;
                            if depth < 0 {
                                balanced = false;
                            }
                        }
                        _ => {}
                    }
                }
                if !balanced || depth != 0 {
                    return None;
                }
                let rewritten =
                    rewrite_modulo_typed_dims_fn(init, int_names, widths, array_dims, fn_returns);
                if init_is_wrapped(init, ty) {
                    out_declarators.push(format!("{name} = {rewritten}"));
                } else {
                    out_declarators.push(format!("{name} = {ty}({rewritten})"));
                }
            }
            None => {
                // Uninitialised declarator in a group (`int a, b = step(x, y);`): keep it,
                // wrapping only the initialised siblings.
                let base = part.split('[').next().unwrap_or(part).trim();
                if !is_ident(base) || part.contains('(') {
                    return None;
                }
                out_declarators.push(part.to_string());
            }
        }
    }
    let qualifier_prefix = if qualifiers.is_empty() {
        String::new()
    } else {
        format!("{} ", qualifiers.join(" "))
    };
    Some(format!(
        "{qualifier_prefix}{ty} {}",
        out_declarators.join(", ")
    ))
}

fn matching_open_before(bytes: &[u8], close_idx: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 0i32;
    for i in (0..=close_idx).rev() {
        match bytes[i] {
            b if b == close => depth += 1,
            b if b == open => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn matching_close_after(bytes: &[u8], open_idx: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 0i32;
    for i in open_idx..bytes.len() {
        match bytes[i] {
            b if b == open => depth += 1,
            b if b == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.'
}

/// Whether the `+`/`-` at `bytes[i]` is an exponent sign of a numeric
/// literal (`1e-3`, `.5e+2`): the `e`/`E` directly before the sign must
/// belong to a token that STARTED as a number (digit/dot-start mantissa
/// of digits with at most one dot, scanned back over the whole token).
/// An identifier ending in digit+`e` (`a1e-3`, where the `-` is a binary
/// minus after the identifier `a1e`) is not a numeric literal.
fn is_numeric_exponent_sign(bytes: &[u8], i: usize) -> bool {
    if i < 2 || !matches!(bytes[i - 1], b'e' | b'E') {
        return false;
    }
    let mut tok = i - 1;
    while tok > 0 && is_ident_byte(bytes[tok - 1]) {
        tok -= 1;
    }
    let mantissa = &bytes[tok..i - 1];
    mantissa
        .first()
        .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
        && mantissa.iter().any(|b| b.is_ascii_digit())
        && mantissa.iter().filter(|b| **b == b'.').count() <= 1
        && mantissa.iter().all(|b| b.is_ascii_digit() || *b == b'.')
}

/// Start of any whitespace/`//`/`/* */` run ending at `pos` (the
/// backwards twin of [`skip_ws_and_comments`]): `pos` moved back over
/// trailing whitespace, then over a trailing block comment (its
/// opener found by a forward stateful scan, so a `/*` inside a line
/// comment or string never poses as the opener) or a trailing line
/// comment on the current line, repeatedly. An unterminated block
/// comment ending at `pos` has no opener landing — the scan stops
/// at the comment start the forward walk reached, if any.
fn skip_ws_and_comments_backwards(bytes: &[u8], mut pos: usize) -> usize {
    loop {
        while pos > 0 && bytes[pos - 1].is_ascii_whitespace() {
            pos -= 1;
        }
        // Trailing block comment `/* … */` ending exactly at `pos`.
        if pos >= 2 && &bytes[pos - 2..pos] == b"*/" {
            if let Some(open_at) = block_comment_open_at(bytes, pos) {
                pos = open_at;
                continue;
            }
        }
        // Trailing line comment on the current line (`// …` up to
        // `pos`, the newline having been trimmed above): the first
        // `//` on the line opens it (a `//` pair cannot be code).
        if pos > 0 && bytes[pos - 1] != b'\n' {
            let line_start = bytes[..pos]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |at| at + 1);
            if let Some(rel) = bytes[line_start..pos].windows(2).position(|w| w == b"//") {
                pos = line_start + rel;
                continue;
            }
        }
        return pos;
    }
}

/// Opener index of the block comment ending exactly at `end`
/// (`bytes[end - 2..end] == "*/"`), found by a forward stateful
/// scan so openers inside line comments/strings never pose as the
/// opener. `None` when the closer is stray text.
fn block_comment_open_at(bytes: &[u8], end: usize) -> Option<usize> {
    let (mut i, mut in_line, mut in_string) = (0usize, false, false);
    let mut block_start: Option<usize> = None;
    while i < bytes.len() {
        if let Some(start) = block_start {
            if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                if i + 2 == end {
                    return Some(start);
                }
                block_start = None;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_line {
            if bytes[i] == b'\n' {
                in_line = false;
            }
            i += 1;
            continue;
        }
        if in_string {
            match bytes[i] {
                b'\\' => i += 1,
                b'"' | b'\n' => in_string = false,
                _ => {}
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'"' => in_string = true,
            b'/' if bytes.get(i + 1) == Some(&b'*') => block_start = Some(i),
            b'/' if bytes.get(i + 1) == Some(&b'/') => in_line = true,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Byte index where the operand ending at the end of `s` starts. Handles calls
/// (`f(x)`), grouping (`(g + 1)`), indexing (`a[0]`), member chains (`a.b[0]`,
/// `get().x`) and plain identifiers/numbers.
fn left_operand_start(s: &str) -> usize {
    let bytes = s.as_bytes();
    // Extend an operand start over a unary sign (`-b % c`, `-f(x) % 2`) and
    // over an exponent sign plus its literal (`1e-3 % c` used to scan back
    // only to `3`). A binary minus (operand char before the sign) and an
    // identifier ending in `e` are not signs of this operand.
    fn extend_sign(bytes: &[u8], mut start: usize) -> usize {
        loop {
            // Separators between a unary sign and its operand are
            // skipped backwards (whitespace and comments, repeated
            // signs included): `- x`, `- /*c*/ x` and `-/*c*/-x` all
            // extend to the first sign, where the immediate-byte
            // check stopped at the separator and left the sign (and
            // for spaced multi-signs, every earlier sign) outside
            // the operand the modulo rewrite wraps.
            let sign_at = skip_ws_and_comments_backwards(bytes, start);
            if sign_at == 0 {
                return start;
            }
            let sign = bytes[sign_at - 1];
            if sign != b'-' && sign != b'+' {
                return start;
            }
            let sign_idx = sign_at - 1;
            if sign_idx >= 1 && matches!(bytes[sign_idx - 1], b'e' | b'E') {
                // Exponent only when the token STARTED as a number:
                // scan the token start back from the `e` and require a
                // digit-start mantissa (digits with at most one dot).
                // An identifier ending in digit+`e` (`a1e-3`, where the
                // `-` is a binary minus after the identifier `a1e`)
                // must not be read as a numeric literal extremum.
                let mut tok = sign_idx - 1;
                while tok > 0 && is_ident_byte(bytes[tok - 1]) {
                    tok -= 1;
                }
                let mantissa = &bytes[tok..sign_idx - 1];
                let starts_number = mantissa
                    .first()
                    .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
                    && mantissa.iter().any(|b| b.is_ascii_digit())
                    && mantissa.iter().filter(|b| **b == b'.').count() <= 1
                    && mantissa.iter().all(|b| b.is_ascii_digit() || *b == b'.');
                if starts_number {
                    start = tok;
                    continue;
                }
            }
            if sign_idx == 0 {
                return 0;
            }
            // Binary-sign test on the last significant byte before
            // the sign (separators skipped): an operand char there
            // (`a -x`, `a /*c*/ - x`, `f(x) -y`) makes this sign
            // binary, so the operand starts after it.
            let before_at = skip_ws_and_comments_backwards(bytes, sign_idx);
            if before_at == 0 {
                return 0;
            }
            let before = bytes[before_at - 1];
            if is_ident_byte(before) || before == b')' || before == b']' {
                return start;
            }
            start = sign_idx;
        }
    }
    let mut end = s.len();
    loop {
        if end == 0 {
            return 0;
        }
        let last = bytes[end - 1];
        if last == b')' || last == b']' {
            let (open, close) = if last == b')' {
                (b'(', b')')
            } else {
                (b'[', b']')
            };
            let Some(open_idx) = matching_open_before(bytes, end - 1, open, close) else {
                return 0;
            };
            // Whitespace between the callee/index base and its `(`/`[`
            // (`f (x) % c`, `arr [0] % c`): skip it before walking the
            // identifier, and skip it again before testing for a chained
            // call/index result (`g(x) f (y)` never occurs, but
            // `get() [0]` does).
            let mut start = open_idx;
            while start > 0 && bytes[start - 1].is_ascii_whitespace() {
                start -= 1;
            }
            while start > 0 && is_ident_byte(bytes[start - 1]) {
                start -= 1;
            }
            let mut pre = start;
            while pre > 0 && bytes[pre - 1].is_ascii_whitespace() {
                pre -= 1;
            }
            if pre > 0 && (bytes[pre - 1] == b')' || bytes[pre - 1] == b']') {
                end = pre;
                continue;
            }
            return extend_sign(bytes, start);
        }
        if is_ident_byte(last) {
            // `v .x % c`: whitespace may sit between the base and a member
            // dot; keep walking across it while ident bytes precede it.
            let mut start = end;
            loop {
                while start > 0 && is_ident_byte(bytes[start - 1]) {
                    start -= 1;
                }
                let mut pre = start;
                while pre > 0 && bytes[pre - 1].is_ascii_whitespace() {
                    pre -= 1;
                }
                if pre < start && pre > 0 && is_ident_byte(bytes[pre - 1]) {
                    start = pre;
                    continue;
                }
                break;
            }
            let mut pre = start;
            while pre > 0 && bytes[pre - 1].is_ascii_whitespace() {
                pre -= 1;
            }
            if pre > 0 && (bytes[pre - 1] == b')' || bytes[pre - 1] == b']') {
                end = pre;
                continue;
            }
            return extend_sign(bytes, start);
        }
        return end;
    }
}

/// Advance past whitespace and `//`/`/* */` comments at `pos` (an
/// unterminated block comment consumes the rest): the modulo operand
/// search skips comments so `x % /* note */ y` still finds its right
/// operand instead of reading the comment opener as a terminator.
fn skip_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes.get(pos) == Some(&b'/') && bytes.get(pos + 1) == Some(&b'*') {
            let mut i = pos + 2;
            let mut closed = None;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    closed = Some(i + 2);
                    break;
                }
                i += 1;
            }
            match closed {
                Some(end) => {
                    pos = end;
                    continue;
                }
                None => return bytes.len(),
            }
        }
        if bytes.get(pos) == Some(&b'/') && bytes.get(pos + 1) == Some(&b'/') {
            let mut i = pos + 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            pos = i;
            continue;
        }
        return pos;
    }
}

/// Whether the `%` at `pos` sits inside a `//` or `/* */` comment (then
/// it is comment text, not an operator, and the rewrite skips it).
fn percent_inside_comment(s: &str, pos: usize) -> bool {
    let bytes = s.as_bytes();
    let (mut block, mut line) = (false, false);
    let mut i = 0usize;
    while i < pos {
        if block {
            if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if line {
            if bytes[i] == b'\n' {
                line = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            line = true;
            i += 2;
            continue;
        }
        i += 1;
    }
    block || line
}

/// Strip consecutive trailing block comments from `s` (the code before
/// them plus the comment text): `a /*c*/ % b` reads its left operand as
/// `a`, not as the comment tail. The caller re-emits the comments.
fn strip_trailing_block_comments(s: &str) -> (&str, String) {
    let mut code = s.trim_end();
    let mut comments: Vec<&str> = Vec::new();
    while code.ends_with("*/") {
        // Find the opener of the TRAILING block comment by scanning
        // forward: the first `/*` that opens a comment whose `*/`
        // ends exactly at the trimmed end. `rfind("/*")` split at an
        // inner opener (`a /* outer /* inner */` read the code as
        // `a /* outer`), and a `/*` inside a `//` comment or a string
        // literal is not an opener at all.
        let bytes = code.as_bytes();
        let mut start: Option<usize> = None;
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    let open = i;
                    i += 2;
                    let mut closed_at_end = false;
                    while i < bytes.len() {
                        if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                            i += 2;
                            closed_at_end = i == bytes.len();
                            break;
                        }
                        i += 1;
                    }
                    if closed_at_end {
                        start = Some(open);
                        break;
                    }
                    // Unterminated (or closed before the end): not the
                    // trailing comment — keep scanning after it.
                    if i >= bytes.len() {
                        break;
                    }
                }
                b'/' if bytes.get(i + 1) == Some(&b'/') => {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                b'"' => {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\n' {
                        if bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                    if i < bytes.len() && bytes[i] == b'"' {
                        i += 1;
                    }
                }
                _ => i += 1,
            }
        }
        let Some(start) = start else {
            break;
        };
        comments.push(code[start..].trim_end());
        code = code[..start].trim_end();
    }
    comments.reverse();
    (code, comments.join(" "))
}

/// `s` with every comment replaced by a space (newlines kept): the
/// operand analysis view, so width/int classification sees the operand
/// tokens, never comment words.
fn comments_removed(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            out.push(' ');
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
        } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            out.push(' ');
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else {
            let ch_len = s[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            out.push_str(&s[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
}

/// `s` with every `//` and `/* */` comment blanked to spaces
/// (newlines and byte length preserved, string literals kept verbatim
/// so comment markers inside them are not comment openers): the
/// shared comment-stripped view for declaration scans
/// ([`declared_function_return_widths`] and twins), whose old
/// `split("//")` cleaning kept block-comment contents as code — a
/// declaration inside `/* … */` counted, and a `(` inside a block
/// comment desynced the matching. Byte-preserving so offsets in the
/// cleaned text still index the original source.
/// `s` with every `/* … */` comment blanked to spaces (byte length and
/// newlines preserved, `//` comments and string literals kept verbatim):
/// whole-source block-comment state in one pass, for scans that must
/// see `//` metadata (combos, uniform comment metadata) but never code
/// or metadata inside a (possibly multi-line) block comment. A `/*`
/// inside a `//` comment is not an opener, and a `//` inside a block
/// comment is blanked with it.
fn mask_block_comments(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out.push(b' ');
                out.push(b' ');
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        out.push(b' ');
                        out.push(b' ');
                        i += 2;
                        break;
                    }
                    out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                // Line comment verbatim to the newline (a `/*` here is data).
                while i < bytes.len() && bytes[i] != b'\n' {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b'"' => {
                out.push(b'"');
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\n' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        out.push(bytes[i]);
                        out.push(bytes[i + 1]);
                        i += 2;
                    } else {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
                if i < bytes.len() && bytes[i] == b'"' {
                    out.push(b'"');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn strip_comments(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out.push(b' ');
                out.push(b' ');
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        out.push(b' ');
                        out.push(b' ');
                        i += 2;
                        break;
                    }
                    out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out.push(b' ');
                    i += 1;
                }
            }
            b'"' => {
                // String literal: copy verbatim (escapes honoured) so a
                // `//`/`/*` inside it is not read as a comment opener.
                out.push(b'"');
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\n' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        out.push(bytes[i]);
                        out.push(bytes[i + 1]);
                        i += 2;
                    } else {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
                if i < bytes.len() && bytes[i] == b'"' {
                    out.push(b'"');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Byte length of the operand at the start of `s` (see [`left_operand_start`]), or 0 when
/// `s` does not start with an operand.
fn right_operand_end(s: &str) -> usize {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return 0;
    }
    // Leading whitespace/comments before the operand (and between a
    // unary sign and its operand: `% - (…)` / `% - vec4(…)` /
    // `% /*c*/ y`) are part of the extraction span, not a terminator.
    let mut pos = skip_ws_and_comments(bytes, 0);
    if pos >= bytes.len() {
        return 0;
    }
    // Unary signs belong to the operand (`% -b`): a RUN of signs with
    // whitespace/comments between them (`% - -b`, `% /*c*/ + -b`)
    // extracts whole instead of failing at the second sign (the
    // single-sign version returned 0 for every multi-sign operand).
    loop {
        if bytes[pos] != b'-' && bytes[pos] != b'+' {
            break;
        }
        let after_sign = skip_ws_and_comments(bytes, pos + 1);
        if after_sign < bytes.len()
            && (bytes[after_sign].is_ascii_alphanumeric()
                || bytes[after_sign] == b'_'
                || bytes[after_sign] == b'('
                || bytes[after_sign] == b'['
                || bytes[after_sign] == b'-'
                || bytes[after_sign] == b'+')
        {
            pos = after_sign;
        } else {
            break;
        }
    }
    let first = bytes[pos];
    let mut end: usize;
    if first == b'(' || first == b'[' {
        let (open, close) = if first == b'(' {
            (b'(', b')')
        } else {
            (b'[', b']')
        };
        let Some(close_idx) = matching_close_after(bytes, pos, open, close) else {
            return 0;
        };
        end = close_idx + 1;
    } else if first.is_ascii_alphabetic() || first == b'_' {
        end = pos;
        while end < bytes.len() && is_ident_byte(bytes[end]) {
            end += 1;
        }
    } else if first.is_ascii_digit() {
        // Exponent signs belong to a DECIMAL literal only: in a hex
        // literal the `e` is a hex digit (`0x1e+2` is `0x1e` then the
        // binary `+`), and a second `e` in one token (`1e2e+3`) is
        // not an exponent either. Gate on a non-hex prefix and a
        // single exponent marker seen so far in the token.
        let is_hex = bytes.get(pos + 1) == Some(&b'x') || bytes.get(pos + 1) == Some(&b'X');
        end = pos;
        while end < bytes.len() {
            let b = bytes[end];
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' {
                end += 1;
            } else if (b == b'-' || b == b'+')
                && end > pos
                && !is_hex
                && bytes[pos..end]
                    .iter()
                    .filter(|&&c| c == b'e' || c == b'E')
                    .count()
                    == 1
                && (bytes[end - 1] == b'e' || bytes[end - 1] == b'E')
            {
                end += 1;
            } else {
                break;
            }
        }
    } else {
        return 0;
    }
    // Suffixes: call arguments, indexing and member access (`f(x)[0].y`),
    // with whitespace allowed before the suffix operator (and after `.`):
    // `f (x)`, `arr [0]`, `v .xy` extract whole.
    loop {
        let j = skip_ws_and_comments(bytes, end);
        if j >= bytes.len() {
            break;
        }
        match bytes[j] {
            b'[' => match matching_close_after(bytes, j, b'[', b']') {
                Some(close_idx) => end = close_idx + 1,
                None => break,
            },
            b'(' => match matching_close_after(bytes, j, b'(', b')') {
                Some(close_idx) => end = close_idx + 1,
                None => break,
            },
            b'.' => {
                let mut k = j + 1;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                let id_start = k;
                while k < bytes.len() && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
                    k += 1;
                }
                if k == id_start {
                    break;
                }
                end = k;
            }
            _ => break,
        }
    }
    end
}

/// Whether `pos` in `s` sits inside an index bracket (`arr[i % 4]`).
/// Retained for analysis callers; the modulo rewrite no longer keeps a
/// `%` merely for sitting in a bracket (see `rewrite_modulo_typed_dims`).
#[allow(dead_code)]
fn inside_index_bracket(s: &str, pos: usize) -> bool {
    let mut stack: Vec<u8> = Vec::new();
    for &b in s[..pos].as_bytes() {
        match b {
            b'[' | b'(' | b'{' => stack.push(b),
            b']' => {
                if stack.last() == Some(&b'[') {
                    stack.pop();
                }
            }
            b')' => {
                if stack.last() == Some(&b'(') {
                    stack.pop();
                }
            }
            b'}' => {
                if stack.last() == Some(&b'{') {
                    stack.pop();
                }
            }
            _ => {}
        }
    }
    stack.contains(&b'[')
}

/// Whether an operand expression is integer-typed for `%` purposes: a bare
/// member/index chain over a declared integer variable, an `int(...)` /
/// `uint(...)` conversion, or an arithmetic expression built only from
/// declared integer variables and integer literals (no unknown-return
/// calls except int-returning ones, no float
/// literals). A lone integer literal is *not* typed here — `float % 32`
/// still converts through `mod()`; the literal only matters once the other
/// operand (or an index context) makes the operation integer.
fn operand_is_integer_typed(op: &str, int_names: &HashSet<String>) -> bool {
    let mut inner = op.trim();
    // Strip leading unary signs and whole-expression grouping parens.
    loop {
        inner = inner.trim();
        if let Some(rest) = inner.strip_prefix('-').or_else(|| inner.strip_prefix('+')) {
            inner = rest.trim_start();
            continue;
        }
        if inner.starts_with('(') {
            if let Some(close) = matching_close_after(inner.as_bytes(), 0, b'(', b')') {
                if close == inner.len() - 1 {
                    inner = inner[1..close].trim();
                    continue;
                }
            }
        }
        break;
    }
    // `int(x)` / `uint(x)` conversions, whitespace-flexible (`int (x)` is
    // the same cast): the type word, optional whitespace, then a paren
    // group spanning the whole operand.
    for ty in ["int", "uint"] {
        if let Some(rest) = inner.strip_prefix(ty) {
            if rest.starts_with(|c: char| c.is_whitespace() || c == '(') {
                let rest = rest.trim_start();
                if rest.starts_with('(') {
                    let open = inner.len() - rest.len();
                    if matching_close_after(inner.as_bytes(), open, b'(', b')')
                        == Some(inner.len() - 1)
                    {
                        return true;
                    }
                }
            }
        }
    }
    // Bare chain over a declared integer base: `v`, `v.x`, `arr[i]`, `a.b[i]`.
    {
        let bytes = inner.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if i > 0 && int_names.contains(&inner[..i]) {
            let mut rest = &inner[i..];
            let mut chain = true;
            loop {
                rest = rest.trim_start();
                if rest.is_empty() {
                    break;
                }
                if rest.starts_with('.') {
                    let after = &rest[1..];
                    let len = after
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .map(char::len_utf8)
                        .sum::<usize>();
                    if len == 0 {
                        chain = false;
                        break;
                    }
                    rest = &after[len..];
                } else if rest.starts_with('[') {
                    match matching_close_after(rest.as_bytes(), 0, b'[', b']') {
                        Some(close) => rest = &rest[close + 1..],
                        None => {
                            chain = false;
                            break;
                        }
                    }
                } else {
                    chain = false;
                    break;
                }
            }
            if chain {
                return true;
            }
        }
    }
    // Arithmetic over integer variables/literals only.
    {
        let bytes = inner.as_bytes();
        let mut idents: Vec<String> = Vec::new();
        let mut has_call = false;
        let mut has_int_call = false;
        let mut has_float = false;
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_digit() {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
                {
                    i += 1;
                }
                let tok = &inner[start..i];
                let is_hex = tok.starts_with("0x") || tok.starts_with("0X");
                if !is_hex && (tok.contains('.') || tok.contains('e') || tok.contains('E')) {
                    has_float = true;
                }
                continue;
            }
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let word = &inner[start..i];
                // A call/constructor other than int/uint has unknown type.
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                // `int (x)` / `uint(x)` casts (whitespace-flexible) are not
                // calls and not variables: skip the type word itself AND
                // its whole interior. The cast result is integer-typed
                // whatever the interior holds (`int(floatVar) + i`), so
                // scanning the interior counted the float operand and
                // read a nested cast subexpression as non-integer.
                let is_int_cast =
                    (word == "int" || word == "uint") && j < bytes.len() && bytes[j] == b'(';
                if is_int_cast {
                    if let Some(close) = matching_close_after(bytes, j, b'(', b')') {
                        has_int_call = true;
                        i = close + 1;
                        continue;
                    }
                }
                if j < bytes.len() && bytes[j] == b'(' && !is_int_cast {
                    // Int-returning calls are integer-typed operands:
                    // declared int functions (merged into `int_names`
                    // by the caller), known int builtins, and int
                    // vector constructors. Their arguments decide
                    // nothing (only the return type does), so the
                    // argument list is skipped whole.
                    let is_int_call = int_names.contains(word)
                        || is_known_int_builtin(word)
                        || matches!(
                            word,
                            "ivec2"
                                | "ivec3"
                                | "ivec4"
                                | "uvec2"
                                | "uvec3"
                                | "uvec4"
                                | "int2"
                                | "int1"
                                | "int3"
                                | "int4"
                                | "uint2"
                                | "uint1"
                                | "uint3"
                                | "uint4"
                        );
                    if is_int_call {
                        if let Some(close) = matching_close_after(bytes, j, b'(', b')') {
                            has_int_call = true;
                            i = close + 1;
                            continue;
                        }
                    }
                    has_call = true;
                }
                // A word right after `.` is a swizzle/member suffix of the
                // previous identifier (`iv.xy`, `v.z`), not an identifier of
                // its own: counting `xy`/`z` as variables made every swizzled
                // integer operand read as non-integer-typed.
                let after_dot = inner[..start].trim_end().ends_with('.');
                if !is_int_cast && !after_dot {
                    idents.push(word.to_string());
                }
                continue;
            }
            i += 1;
        }
        (!idents.is_empty() || has_int_call)
            && !has_call
            && !has_float
            && idents.iter().all(|id| int_names.contains(id.as_str()))
    }
}

/// Whether an operand is a lone integer literal (`32`, `-1`, `0x10u`,
/// `(32)`). For `%` retention a literal counts as integer-typed — but only
/// together with an integer-typed other operand (see
/// [`rewrite_modulo_typed`]): `intVar % 32` stays integer `%`, while
/// `floatVar % 32` still converts through float `mod()`.
fn operand_is_int_literal(op: &str) -> bool {
    let mut inner = op.trim();
    loop {
        inner = inner.trim();
        if let Some(rest) = inner.strip_prefix('-').or_else(|| inner.strip_prefix('+')) {
            inner = rest.trim_start();
            continue;
        }
        if inner.starts_with('(') {
            if let Some(close) = matching_close_after(inner.as_bytes(), 0, b'(', b')') {
                if close == inner.len() - 1 {
                    inner = inner[1..close].trim();
                    continue;
                }
            }
        }
        break;
    }
    let bytes = inner.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() {
        return false;
    }
    let mut i = 0usize;
    if bytes.len() > 2 && bytes[0] == b'0' && matches!(bytes[1], b'x' | b'X') {
        i = 2;
        let hex_start = i;
        while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
            i += 1;
        }
        if i == hex_start {
            return false;
        }
    } else if bytes.len() > 2 && bytes[0] == b'0' && matches!(bytes[1], b'b' | b'B') {
        // HLSL binary literal (`0b1010`): integer-typed like hex.
        i = 2;
        let bin_start = i;
        while i < bytes.len() && matches!(bytes[i], b'0' | b'1') {
            i += 1;
        }
        if i == bin_start {
            return false;
        }
    } else {
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    while i < bytes.len() && matches!(bytes[i], b'u' | b'U' | b'l' | b'L') {
        i += 1;
    }
    i == bytes.len()
}

/// `a % b` -> `mod(float(a), float(b))` for the leftmost `%`, repeated for chains. Both
/// operands may be calls, parenthesised expressions, index/member chains or literals:
/// the previous version truncated a call operand to its argument list (`f(x) % 32`
/// became `mod(float((x)), ...)`), which miscompiled every function-call left operand.
///
/// Integer contexts keep their `%` (GLSL ES 3.0 `%` on ints is valid and
/// keeps the truncated-remainder semantics `mod()` lacks for negatives):
/// a `%` with *both* operands integer-typed (see
/// [`operand_is_integer_typed`]) is left alone, wherever it sits — an index
/// bracket alone does not qualify (a float modulo inside an `int(…)`
/// conversion still converts); a mixed float/int `%` converts through
/// float `mod()`.
/// Width of a `%` operand for the float()-wrap decision: `Some(1)` for
/// scalars/literals, the vector width for declared vectors, swizzles and
/// vector constructors, the widest operand for a binary chain, and `None`
/// for unknown (call results etc. — treated as scalar by the caller).
#[allow(dead_code)] // test/entry compat wrapper
fn modulo_operand_width(op: &str, widths: &HashMap<String, usize>) -> Option<usize> {
    modulo_operand_width_depth(op, widths, &HashMap::new(), &HashMap::new(), 0)
}

#[allow(dead_code)] // entry-compat wrapper (typed_fn is the live path)
fn modulo_operand_width_typed(
    op: &str,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
) -> Option<usize> {
    modulo_operand_width_depth(op, widths, array_dims, &HashMap::new(), 0)
}

/// [`modulo_operand_width_typed`] with declared function return
/// widths threaded in: a call operand (`getWide() % 2.0`, a sampling
/// builtin) takes its width from the callee instead of reading as
/// unknown/scalar.
fn modulo_operand_width_typed_fn(
    op: &str,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
) -> Option<usize> {
    modulo_operand_width_depth(op, widths, array_dims, fn_returns, 0)
}

/// Depth-capped worker for [`modulo_operand_width`]: a long binary chain
/// (`a+a+a+…`) recursed once per operator and overflowed the stack on
/// pathological operands. Past the cap the width is unknown (`None`,
/// fail-closed) instead of recursing further.
fn modulo_operand_width_depth(
    op: &str,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
    level: usize,
) -> Option<usize> {
    if level > 256 {
        return None;
    }
    let mut s = op.trim();
    loop {
        s = s.trim();
        // Unary signs do not change width (`-v.xy`, `-(a + b)`, `-vec2(…)`):
        // strip them (interleaved with paren unwrapping) before classifying.
        if let Some(rest) = s.strip_prefix('-').or_else(|| s.strip_prefix('+')) {
            s = rest;
            continue;
        }
        if s.starts_with('(') {
            if let Some(close) = matching_close_after(s.as_bytes(), 0, b'(', b')') {
                if close == s.len() - 1 {
                    s = s[1..close].trim();
                    continue;
                }
            }
        }
        break;
    }
    if is_numeric_literal(s) {
        return Some(1);
    }
    for (name, w) in [
        ("vec4", 4usize),
        ("float4", 4),
        ("ivec4", 4),
        ("uvec4", 4),
        ("int4", 4),
        ("uint4", 4),
        ("CAST4", 4),
        ("vec3", 3),
        ("float3", 3),
        ("ivec3", 3),
        ("uvec3", 3),
        ("int3", 3),
        ("uint3", 3),
        ("CAST3", 3),
        ("vec2", 2),
        ("float2", 2),
        ("ivec2", 2),
        ("uvec2", 2),
        ("int2", 2),
        ("uint2", 2),
        ("CAST2", 2),
        ("float1", 1),
        ("int1", 1),
        ("uint1", 1),
        ("bool1", 1),
    ] {
        if let Some(rest) = s.strip_prefix(name) {
            let rest = rest.trim_start();
            if rest.starts_with('(') {
                if let Some(close) = matching_close_after(rest.as_bytes(), 0, b'(', b')') {
                    if close == rest.len() - 1 {
                        return Some(w);
                    }
                }
            }
        }
    }
    if is_ident(s) {
        return widths.get(s).copied();
    }
    // Whole-expression call result: sampling builtins return vec4,
    // constructors encode their width in the spelling, scalar casts
    // return 1, and a declared user function's return width comes
    // from `fn_returns` (threaded from the enclosing pass). Unknown
    // callees stay unknown (None -> scalar by the caller).
    {
        let name_end = s
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(s.len());
        let callee = &s[..name_end];
        let rest = s[name_end..].trim_start();
        if !callee.is_empty() && is_ident(callee) && rest.starts_with('(') {
            if let Some(close) = matching_close_after(rest.as_bytes(), 0, b'(', b')') {
                if close == rest.len() - 1 {
                    if let Some(w) = texcoord_ctor_width(callee) {
                        return Some(w);
                    }
                    if matches!(callee, "float" | "int" | "uint" | "bool") {
                        return Some(1);
                    }
                    if let Some(w) = fn_returns.get(callee) {
                        return Some(*w);
                    }
                    if is_sampling_call_name(callee) {
                        return Some(4);
                    }
                }
            }
        }
    }
    // A generated `mod(a, b)` (from an earlier `%` rewrite in a chain)
    // takes its width from its operands: `vec2var % a % b` rewrites the
    // first `%` to a vec2 `mod(...)`, and the chained second rewrite must
    // see that vec2 width instead of treating the call as scalar/unknown
    // (which produced an invalid `float(mod(vec2…))` wrap).
    for name in ["mod", "fmod"] {
        if let Some(rest) = s.strip_prefix(name) {
            let rest = rest.trim_start();
            if rest.starts_with('(') {
                if let Some(close) = matching_close_after(rest.as_bytes(), 0, b'(', b')') {
                    if close == rest.len() - 1 {
                        let mut best: Option<usize> = None;
                        for arg in split_top_level_commas(&rest[1..close]) {
                            if let Some(w) = modulo_operand_width_depth(
                                arg,
                                widths,
                                array_dims,
                                fn_returns,
                                level + 1,
                            ) {
                                best = Some(best.unwrap_or(0).max(w));
                            }
                        }
                        return best;
                    }
                }
            }
        }
    }
    // Ternary operand: the width follows its branches (widest branch
    // wins), like the widening analysis — a binary scan here would split
    // on operators inside the branches and misjudge the width.
    {
        let bytes = s.as_bytes();
        let mut depth = 0i32;
        let mut question = None;
        for (i, &b) in bytes.iter().enumerate() {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b'?' if depth <= 0 => {
                    question = Some(i);
                    break;
                }
                _ => {}
            }
        }
        if let Some(q) = question {
            let mut nested = 0i32;
            let mut d = 0i32;
            let mut colon = None;
            for (i, &b) in bytes.iter().enumerate().skip(q + 1) {
                match b {
                    b'(' | b'[' | b'{' => d += 1,
                    b')' | b']' | b'}' => d -= 1,
                    b'?' if d <= 0 => nested += 1,
                    b':' if d <= 0 => {
                        if nested == 0 {
                            colon = Some(i);
                            break;
                        }
                        nested -= 1;
                    }
                    _ => {}
                }
            }
            if let Some(c) = colon {
                let tw = modulo_operand_width_depth(
                    &s[q + 1..c],
                    widths,
                    array_dims,
                    fn_returns,
                    level + 1,
                );
                let ew = modulo_operand_width_depth(
                    &s[c + 1..],
                    widths,
                    array_dims,
                    fn_returns,
                    level + 1,
                );
                return match (tw, ew) {
                    (Some(a), Some(bv)) => Some(a.max(bv)),
                    (Some(a), None) => Some(a),
                    (None, Some(bv)) => Some(bv),
                    (None, None) => None,
                };
            }
        }
    }
    // Binary chain: the widest operand wins (`a * b.xy`).
    {
        let bytes = s.as_bytes();
        let mut depth = 0i32;
        for (i, &b) in bytes.iter().enumerate() {
            match b {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b'*' | b'/' | b'+' | b'-'
                    if depth == 0
                        && i > 0
                        // Exponent sign only for a numeric-literal token:
                        // `1e-3`/`1e+3` count, an identifier ending in
                        // digit+`e` (`a1e-3`, `value-1.0`) is a binary minus.
                        && !(matches!(b, b'-' | b'+') && is_numeric_exponent_sign(bytes, i)) =>
                {
                    let lw = modulo_operand_width_depth(
                        &s[..i],
                        widths,
                        array_dims,
                        fn_returns,
                        level + 1,
                    );
                    let rw = modulo_operand_width_depth(
                        &s[i + 1..],
                        widths,
                        array_dims,
                        fn_returns,
                        level + 1,
                    );
                    return match (lw, rw) {
                        (Some(a), Some(bv)) => Some(a.max(bv)),
                        (Some(a), None) => Some(a),
                        (None, Some(bv)) => Some(bv),
                        (None, None) => None,
                    };
                }
                _ => {}
            }
        }
    }
    // Trailing swizzle on a simple base (`v.xy`, `arr[i].z`, `get().xy`).
    if let Some(dot) = s.rfind('.') {
        let sw = &s[dot + 1..];
        let before = &s[..dot];
        if (1..=4).contains(&sw.len())
            && sw.chars().all(|c| "xyzwrgba".contains(c))
            && before
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == ')' || c == ']')
        {
            return Some(sw.len());
        }
    }
    // Indexed element (same discrimination as the widening analysis):
    // indexing a *vector* (`vec4 v; v[i]`) yields a scalar, indexing a
    // declared *array* (`vec4 arr[4]; arr[i]`) yields its element width.
    // `array_dims` (declared bracket groups) tells the two apart — the
    // declared width alone cannot, and returning the vector width here made
    // `vec4(float(v[i]))` wrap a scalar into a vector-typed `mod()` operand.
    if s.ends_with(']') {
        let mut base = s;
        let mut indices = 0usize;
        loop {
            if !base.ends_with(']') {
                break;
            }
            let mut depth = 0i32;
            let mut open = None;
            for (i, &b) in base.as_bytes().iter().enumerate().rev() {
                match b {
                    b']' => depth += 1,
                    b'[' => {
                        depth -= 1;
                        if depth == 0 {
                            open = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(open) = open else { break };
            base = base[..open].trim_end();
            indices += 1;
            if !base.ends_with(']') {
                if is_ident(base) {
                    let dims = array_dims.get(base).copied().unwrap_or(0);
                    if indices <= dims && dims > 0 {
                        return widths.get(base).copied();
                    }
                    return Some(1);
                }
                break;
            }
        }
    }
    // Indexed call result (`getWide()[0]`, `texture(t, uv)[0]`):
    // indexing a vector/sampling result yields a scalar when the
    // callee width is known.
    if s.ends_with(']') {
        let mut base = s;
        while base.ends_with(']') {
            let mut depth = 0i32;
            let mut open = None;
            for (i, &b) in base.as_bytes().iter().enumerate().rev() {
                match b {
                    b']' => depth += 1,
                    b'[' => {
                        depth -= 1;
                        if depth == 0 {
                            open = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(open) = open else { break };
            base = base[..open].trim_end();
            if base.is_empty() {
                break;
            }
        }
        if base.len() < s.len() && !base.is_empty() {
            if modulo_operand_width_depth(base, widths, array_dims, fn_returns, level + 1).is_some()
            {
                return Some(1);
            }
        }
    }
    None
}

/// Whether `op` is an int-vector constructor call (`ivec2(…)` etc.),
/// allowing whole-expression grouping parens and a postfix
/// swizzle/index chain (`(ivec2(…))`, `ivec2(…).xy`, `ivec2(…)[0]`):
/// the result stays integer-typed through all of them.
fn operand_is_int_vector_ctor(op: &str) -> bool {
    let mut s = op.trim();
    // Unwrap until stable, in sign -> parens -> postfix order each round:
    // `(ivec2(a,b).xy)`, `-ivec2(a,b)`, `(ivec2(a,b))[0]` and friends all
    // hide the constructor behind a different layer first, so a single
    // postfix-then-parens pass misses them and the `%` converts to float.
    loop {
        let before = s;
        s = s.trim();
        if let Some(rest) = s.strip_prefix('-').or_else(|| s.strip_prefix('+')) {
            s = rest.trim_start();
        }
        if s.starts_with('(')
            && matching_close_after(s.as_bytes(), 0, b'(', b')') == Some(s.len() - 1)
        {
            s = s[1..s.len() - 1].trim();
        }
        // Strip one trailing postfix (`.swizzle` / `[index]`).
        if s.ends_with(']') {
            // Find the matching `[` scanning backwards with nesting.
            let bytes = s.as_bytes();
            let mut depth = 0i32;
            let mut open = None;
            for i in (0..bytes.len()).rev() {
                match bytes[i] {
                    b']' => depth += 1,
                    b'[' => {
                        depth -= 1;
                        if depth == 0 {
                            open = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(o) = open {
                s = s[..o].trim_end();
            }
        } else {
            // Trailing swizzle: `.` + 1..=4 swizzle chars at the very end.
            let run = s
                .chars()
                .rev()
                .take_while(|c| "xyzwrgba".contains(*c))
                .count();
            if (1..=4).contains(&run) && s.len() > run && s[..s.len() - run].ends_with('.') {
                s = s[..s.len() - run - 1].trim_end();
            }
        }
        if s == before {
            break;
        }
    }
    for name in [
        "ivec2", "ivec3", "ivec4", "uvec2", "uvec3", "uvec4", "int1", "int2", "int3", "int4",
        "uint1", "uint2", "uint3", "uint4",
    ] {
        if let Some(rest) = s.strip_prefix(name) {
            let rest = rest.trim_start();
            if rest.starts_with('(') {
                if let Some(close) = matching_close_after(rest.as_bytes(), 0, b'(', b')') {
                    if close == rest.len() - 1 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[allow(dead_code)] // test/entry compat wrapper
fn rewrite_modulo(expr: &str) -> String {
    rewrite_modulo_typed(expr, &HashSet::new(), &HashMap::new())
}

#[allow(dead_code)] // test/entry compat wrapper
fn rewrite_modulo_typed(
    expr: &str,
    int_names: &HashSet<String>,
    widths: &HashMap<String, usize>,
) -> String {
    rewrite_modulo_typed_dims(expr, int_names, widths, &HashMap::new())
}

fn rewrite_modulo_typed_dims(
    expr: &str,
    int_names: &HashSet<String>,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
) -> String {
    rewrite_modulo_typed_dims_fn(expr, int_names, widths, array_dims, &HashMap::new())
}

/// [`rewrite_modulo_typed_dims`] with declared function return
/// widths: call operands take their width from the callee's
/// declared return (and sampling builtins read as vec4), so
/// `wide() % 2.0` promotes the literal to vec4 instead of wrapping
/// the call result in `float(...)`.
fn rewrite_modulo_typed_dims_fn(
    expr: &str,
    int_names: &HashSet<String>,
    widths: &HashMap<String, usize>,
    array_dims: &HashMap<String, usize>,
    fn_returns: &HashMap<String, usize>,
) -> String {
    let mut s = expr.to_string();
    let mut searched = 0usize;
    // Loop until no `%` remains (integer-kept `%`s are searched past): the
    // old 8-rewrite cap left later float `%` operators unrewritten, which
    // naga's GLSL front end rejects outright. Each rewrite removes the
    // targeted `%`, so this terminates.
    loop {
        let Some(rel) = s[searched..].find('%') else {
            break;
        };
        let pos = searched + rel;
        // A `%` inside a comment is text, not an operator: skip it and
        // keep scanning (the old break abandoned every later `%`).
        if percent_inside_comment(&s, pos) {
            searched = pos + 1;
            continue;
        }
        let (left, right) = (&s[..pos], &s[pos + 1..]);
        // Trailing block comments between the operand and `%` are not
        // part of the operand (`a /*c*/ % b`); they are re-emitted
        // after the wrapped left operand below.
        let (l, left_comment) = strip_trailing_block_comments(left.trim_end());
        let mut lstart = left_operand_start(l);
        // Extend over a multiplicative chain at the same precedence: `a * b % c`
        // is `(a * b) % c`, so the left operand is the whole chain, not just `b`
        // (`a * mod(float(b), float(c))` changed the value). `+`/`-` stop the walk.
        loop {
            let before = l[..lstart].trim_end();
            let Some(op) = before.as_bytes().last().copied() else {
                break;
            };
            if op != b'*' && op != b'/' {
                break;
            }
            // Not a comment opener (`/*`, `//`) masquerading as an operator.
            if op == b'/' && before[..before.len() - 1].ends_with(['/', '*']) {
                break;
            }
            let prev = before[..before.len() - 1].trim_end();
            if prev.is_empty() {
                break;
            }
            let (prev_code, _) = strip_trailing_block_comments(prev);
            let prev_start = left_operand_start(prev_code);
            if prev_start >= prev_code.len() {
                break;
            }
            lstart = prev_start;
        }
        let r = right.trim_start();
        let rlen = right_operand_end(r);
        if rlen == 0 || lstart >= l.len() {
            // No operand span on one side (e.g. a `%` whose right side
            // is only a comment): skip THIS `%` and keep scanning
            // instead of abandoning every later operator.
            searched = pos + 1;
            continue;
        }
        let left_op = &l[lstart..];
        let right_op = &r[..rlen];
        // Analysis views with comments removed (width/int reads see
        // operand tokens only); the originals (comments included) are
        // what gets wrapped, so comments survive inside the operand.
        let left_clean = comments_removed(left_op);
        let right_clean = comments_removed(right_op);
        // Integer contexts keep `%`: only an operation whose operands are
        // *both* integer-typed is integer arithmetic (whose `%` GLSL accepts with
        // HLSL's sign semantics). A mixed `float % int` / `int % float`
        // converts through float `mod()` like any float operation; a lone
        // integer literal counts as integer-typed for this pairing, so
        // `intVar % 32` keeps its `%` while `floatVar % 32` converts.
        // Int-vector constructors (parenthesized/swizzled/indexed) are
        // integer-typed too: `ivec2(-5, 3) % 2` must keep its `%` —
        // converting through float `mod()` flips negative remainders.
        let left_int = operand_is_integer_typed(&left_clean, int_names)
            || operand_is_int_literal(&left_clean)
            || operand_is_int_vector_ctor(&left_clean);
        let right_int = operand_is_integer_typed(&right_clean, int_names)
            || operand_is_int_literal(&right_clean)
            || operand_is_int_vector_ctor(&right_clean);
        // Keep `%` only for a both-integer operation (see above): sitting
        // inside an index bracket does not by itself make the modulo
        // integer — a float modulo inside an `int(…)` index conversion
        // (`arr[int(f % g)]`) still converts through float `mod()` here
        // and the surrounding `int(…)` produces the index.
        if left_int && right_int {
            searched = pos + 1;
            continue;
        }
        // `float()` wraps only scalar operands: `float(vec)` is invalid
        // GLSL. A vector operand stays bare, a scalar operand is promoted
        // to the vector width (`vecN(float(x))`), and an int-vector operand
        // converts to the float vector (`vecN(ivec)`), so `mod()` always
        // sees two same-width float vectors — or two scalars, as before.
        let lw = modulo_operand_width_typed_fn(&left_clean, widths, array_dims, fn_returns);
        let rw = modulo_operand_width_typed_fn(&right_clean, widths, array_dims, fn_returns);
        let target = lw
            .filter(|w| *w > 0)
            .unwrap_or(1)
            .max(rw.filter(|w| *w > 0).unwrap_or(1))
            .min(4);
        let wrap = |op: &str, w: Option<usize>, int_typed: bool| -> String {
            if target <= 1 {
                format!("float({op})")
            } else {
                match w {
                    Some(width) if width >= target && !int_typed => op.to_string(),
                    Some(width) if width > 1 => format!("vec{target}({op})"),
                    _ => format!("vec{target}(float({op}))"),
                }
            }
        };
        let left_wrapped = wrap(
            left_op,
            lw,
            left_int || operand_is_int_vector_ctor(&left_clean),
        );
        let right_wrapped = wrap(
            right_op,
            rw,
            right_int || operand_is_int_vector_ctor(&right_clean),
        );
        let left_suffix = if left_comment.is_empty() {
            String::new()
        } else {
            format!(" {left_comment}")
        };
        let candidate = format!(
            "{}mod({}{}, {}){}",
            &l[..lstart],
            left_wrapped,
            left_suffix,
            right_wrapped,
            &r[rlen..]
        );
        // Chained `%` nests `mod(float(mod(…)))` one level per operator:
        // a few hundred chained operators would push the rewritten
        // expression past `MAX_SHADER_NESTING` and into naga's recursive
        // parser. Cap the rewrite here — past the depth the remaining
        // `%`s stay unwrapped (a parse error downstream, never a stack
        // overflow); the strict-pair guard below re-checks the whole
        // rewritten shader as a backstop.
        if max_bracket_depth(&candidate) > MAX_SHADER_NESTING {
            break;
        }
        // Left-to-right cursor, never reset: everything up to the end
        // of the inserted `, ` (just before the wrapped right operand)
        // is decided — integer-kept `%`s, comment `%`s, and the just
        // rewritten operator — so the next search resumes there in a
        // single pass instead of rescanning from 0 after every rewrite
        // (which re-decided every earlier `%` per rewrite).
        searched = lstart + "mod(".len() + left_wrapped.len() + left_suffix.len() + ", ".len();
        s = candidate;
    }
    s
}

#[derive(Debug, Clone)]
pub struct ReflectedUniformField {
    pub name: String,
    pub glsl_type: String,
    pub byte_offset: usize,
    pub byte_size: usize,
}

pub struct CompiledWeShaderPair {
    pub vertex_module: wgpu::ShaderModule,
    pub fragment_module: wgpu::ShaderModule,
    pub uniform_fields: Vec<ReflectedUniformField>,
    pub uniform_buffer_size: usize,
}

/// Device-free output of the GLSL -> `naga` translation step (validated IR + emitted WGSL).
#[derive(Debug)]
pub struct TranslatedWeShaderPair {
    /// `#version 450` GLSL actually fed to `naga::front::glsl` (useful for diagnostics).
    pub vertex_glsl450: String,
    pub fragment_glsl450: String,
    pub vertex_naga: naga::Module,
    pub fragment_naga: naga::Module,
    /// WGSL re-emitted from the validated `naga` modules (what gets handed to `wgpu`).
    pub vertex_wgsl: String,
    pub fragment_wgsl: String,
    pub uniform_fields: Vec<ReflectedUniformField>,
    pub uniform_buffer_size: usize,
}

/// Applies Rules 4 and 5, assigns deterministic locations, packs loose non-sampler uniforms into
/// a std140 UBO at (set = 0, binding = 0), splits each `sampler2D g_TextureN` into a
/// `texture2D` at (set = 1, binding = N) and a `sampler` at (set = 1, binding = N + 8),
/// parses both stages via `naga::front::glsl::Frontend`, validates them with
/// `naga::valid::Validator`, and re-emits WGSL. Pure CPU; no `wgpu::Device` required.
/// Deepest `(`/`[`/`{` nesting a Workshop shader may have. Real shaders stay under a few
/// dozen; the GLSL parser recurses per level, and thousands of levels overflow the render
/// thread's stack, which kills the process (no panic to recover from).
const MAX_SHADER_NESTING: usize = 256;

/// Deepest bracket nesting in `src` (unbalanced closers are ignored).
/// Masked scan: brackets inside `//`/`/* … */` comments and string
/// literals never count — a comment or string carrying a few hundred
/// bracket characters used to trip the nesting guard and reject an
/// otherwise shallow shader (and a bracket in a string could also
/// mask real depth by closing phantom levels).
fn max_bracket_depth(src: &str) -> usize {
    let bytes = src.as_bytes();
    let (mut depth, mut max) = (0usize, 0usize);
    let (mut i, mut in_line_comment, mut in_block_comment, mut in_string) =
        (0usize, false, false, false);
    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                // Nested opener inside a block comment: still comment.
                i += 2;
                continue;
            }
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                in_line_comment = true;
                i += 2;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                in_block_comment = true;
                i += 2;
            }
            b'"' => {
                in_string = true;
                i += 1;
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                max = max.max(depth);
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    max
}

pub fn translate_we_shader_pair(
    label: &str,
    raw_vert_preprocessed: &str,
    raw_frag_preprocessed: &str,
) -> Result<TranslatedWeShaderPair, String> {
    for (stage, src) in [
        ("Vertex", raw_vert_preprocessed),
        ("Fragment", raw_frag_preprocessed),
    ] {
        if max_bracket_depth(src) > MAX_SHADER_NESTING {
            return Err(format!(
                "{stage} shader in {label} nests brackets more than {MAX_SHADER_NESTING} deep"
            ));
        }
    }
    let first = match translate_we_shader_pair_strict(
        label,
        raw_vert_preprocessed,
        raw_frag_preprocessed,
    ) {
        Ok(translated) => return Ok(translated),
        Err(first) => first,
    };
    // Retry with HLSL-style lax builtin overloads (mixed vector widths).
    let add = |src: &str| {
        let overloads = crate::shader_compat::lax_builtin_overloads(src);
        let marker = "#define sample we_sample\n";
        match src.find(marker) {
            Some(at) if !overloads.is_empty() => {
                let at = at + marker.len();
                Some(format!("{}{}{}", &src[..at], overloads, &src[at..]))
            }
            _ => None,
        }
    };
    let (vert, frag) = (add(raw_vert_preprocessed), add(raw_frag_preprocessed));
    if vert.is_none() && frag.is_none() {
        return Err(first);
    }
    translate_we_shader_pair_strict(
        label,
        vert.as_deref().unwrap_or(raw_vert_preprocessed),
        frag.as_deref().unwrap_or(raw_frag_preprocessed),
    )
    .map_err(|retry| format!("{first} [lax-overload retry: {retry}]"))
}

fn translate_we_shader_pair_strict(
    label: &str,
    raw_vert_preprocessed: &str,
    raw_frag_preprocessed: &str,
) -> Result<TranslatedWeShaderPair, String> {
    let linked_vert =
        apply_linked_varying_compatibility(raw_vert_preprocessed, raw_frag_preprocessed);
    let linked_frag = apply_fragment_texcoord_compatibility(raw_frag_preprocessed);
    let linked_vert = apply_truncating_assignment_compatibility(&linked_vert);
    let linked_frag = apply_truncating_assignment_compatibility(&linked_frag);
    let linked_vert = apply_scalar_conversion_compatibility(&linked_vert);
    let linked_frag = apply_scalar_conversion_compatibility(&linked_frag);
    let linked_frag = crate::shader_compat::localize_fragment_varyings(&linked_vert, &linked_frag);

    let (vert_450, frag_450, uniform_fields, ubo_size) =
        upgrade_to_naga_glsl450(&linked_vert, &linked_frag);

    // Re-run the nesting guard on the *rewritten* output: the raw-input
    // check in `translate_we_shader_pair` cannot see nesting introduced
    // by the rewrites above (e.g. `mod(float(mod(…)))` per chained `%`),
    // and naga's parser recurses per bracket level.
    for (stage, src) in [("Vertex", &vert_450), ("Fragment", &frag_450)] {
        if max_bracket_depth(src) > MAX_SHADER_NESTING {
            return Err(format!(
                "{stage} shader in {label} nests brackets more than {MAX_SHADER_NESTING} deep after rewriting"
            ));
        }
    }

    let mut frontend = naga::front::glsl::Frontend::default();

    let vert_naga = frontend
        .parse(
            &naga::front::glsl::Options::from(naga::ShaderStage::Vertex),
            &vert_450,
        )
        .map_err(|errs| {
            format!(
                "Vertex GLSL parse error in {label}: {}",
                describe_parse_errors(&vert_450, &errs)
            )
        })?;

    let frag_450 = drop_unwritten_fragment_inputs(&frag_450, &vert_naga);
    let frag_naga = frontend
        .parse(
            &naga::front::glsl::Options::from(naga::ShaderStage::Fragment),
            &frag_450,
        )
        .map_err(|errs| {
            format!(
                "Fragment GLSL parse error in {label}: {}",
                describe_parse_errors(&frag_450, &errs)
            )
        })?;

    let vertex_wgsl = naga_module_to_wgsl(&vert_naga)
        .map_err(|e| format!("Vertex shader validation error in {label}: {e}"))?;
    let fragment_wgsl = naga_module_to_wgsl(&frag_naga)
        .map_err(|e| format!("Fragment shader validation error in {label}: {e}"))?;

    Ok(TranslatedWeShaderPair {
        vertex_glsl450: vert_450,
        fragment_glsl450: frag_450,
        vertex_naga: vert_naga,
        fragment_naga: frag_naga,
        vertex_wgsl,
        fragment_wgsl,
        uniform_fields,
        uniform_buffer_size: ubo_size.max(16),
    })
}

/// Each parse error's kind plus the offending source line, so logs show what failed.
fn describe_parse_errors(src: &str, errs: &naga::front::glsl::ParseErrors) -> String {
    let mut out = String::new();
    for e in &errs.errors {
        let line = e
            .meta
            .to_range()
            .and_then(|r| src.get(..r.start).map(|head| head.matches('\n').count()))
            .and_then(|n| src.lines().nth(n))
            .unwrap_or("");
        out.push_str(&format!("{:?} at `{}`; ", e.kind, line.trim()));
    }
    out
}

/// Stock shaders leave fragment varyings behind that the vertex stage does not write (unused
/// leftovers such as `v_Scroll`, or ones the vertex stage only declares under an inactive combo).
/// A pipeline rejects such an unmatched input, so each becomes a zero-initialised private global.
fn drop_unwritten_fragment_inputs(frag_450: &str, vert: &naga::Module) -> String {
    let written: std::collections::HashSet<u32> = vert
        .entry_points
        .iter()
        .filter_map(|ep| ep.function.result.as_ref())
        .flat_map(|result| {
            let mut locations = Vec::new();
            let mut push = |binding: &Option<naga::Binding>| {
                if let Some(naga::Binding::Location { location, .. }) = binding {
                    locations.push(*location);
                }
            };
            push(&result.binding);
            if let naga::TypeInner::Struct { members, .. } = &vert.types[result.ty].inner {
                members.iter().for_each(|m| push(&m.binding));
            }
            locations
        })
        .collect();
    let mut out = String::with_capacity(frag_450.len());
    for line in frag_450.lines() {
        // Spacing-flexible `layout(location=N) in …` parse: only the
        // canonical `layout(location = N) in ` spelling matched before,
        // so a user `layout(location=3) in` input was never dropped.
        let unwritten = (|| -> Option<String> {
            let trimmed = line.trim();
            let after_layout = trimmed.strip_prefix("layout")?.trim_start();
            let inner = after_layout.strip_prefix('(')?;
            let close = inner.find(')')?;
            let loc = inner[..close].split(',').find_map(|part| {
                let part = part.trim().strip_prefix("location")?.trim_start();
                part.strip_prefix('=')?.trim().parse::<u32>().ok()
            })?;
            if written.contains(&loc) {
                return None;
            }
            let mut after = inner[close + 1..].trim_start();
            // Interpolation qualifiers sit between the layout and `in`
            // (`layout(location = 0) flat in vec4 …`, as the 450 rewrite
            // now emits): skip them so an unwritten flat input is still
            // recognised (and dropped to a plain private global below).
            loop {
                let first = after.split_whitespace().next().unwrap_or("");
                if matches!(
                    first,
                    "flat" | "centroid" | "noperspective" | "sample" | "smooth" | "invariant"
                ) && after.len() > first.len()
                {
                    after = after[first.len()..].trim_start();
                } else {
                    break;
                }
            }
            let decl = after.strip_prefix("in")?;
            if !decl.is_empty() && !decl.starts_with(char::is_whitespace) {
                return None;
            }
            Some(decl.trim_start().to_string())
        })();
        let unwritten = unwritten.as_deref();
        match unwritten {
            Some(decl) => out.push_str(decl),
            None => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// Validates a `naga::Module` and writes it back out as WGSL.
pub fn naga_module_to_wgsl(module: &naga::Module) -> Result<String, String> {
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::default(),
    )
    .validate(module)
    .map_err(|e| format!("{:?}", e.into_inner()))?;
    let wgsl =
        naga::back::wgsl::write_string(module, &info, naga::back::wgsl::WriterFlags::empty())
            .map_err(|e| e.to_string())?;
    // `wgpu` re-parses the WGSL, and WGSL is stricter than the GLSL-derived IR (for example
    // uniform array strides), so check the emitted text the same way before handing it over.
    let reparsed = naga::front::wgsl::parse_str(&wgsl).map_err(|e| e.emit_to_string(&wgsl))?;
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::default(),
    )
    .validate(&reparsed)
    .map_err(|e| format!("{:?}", e.into_inner()))?;
    Ok(wgsl)
}

/// Wraps a generated WGSL fragment entry point so its OUTPUT is clamped
/// in-shader: renames the generated `main` to `tp_main_clamped_impl`
/// and appends a new `main` with the identical signature that calls it
/// and clamps the returned rgb to the pass's blend source bounds
/// (`src_min`/`src_max`, the `blend_bounded_wgsl` pattern: multiply
/// `[-1, 1]`, screen `[0, 1]`, additive/normal/translucent `±32752`)
/// and alpha to `[0, 1]` (NaN -> 0, tested pre-clamp like the rgb).
/// Custom WE passes previously wrote arbitrary output (unclamped
/// alpha included) into `rgba16161616f` FBOs, so a single
/// multiply/screen/translucent/additive draw could overflow the
/// blend unit to inf/NaN in the half-float target. Returns the
/// source unchanged when the entry point cannot be recognised (no
/// `@fragment fn main(...) -> ... vec4 ...` shape): the unwrapped shader
/// still compiles, it just keeps the old residual risk.
fn wrap_fragment_output_clamp(wgsl: &str, src_min: f32, src_max: f32) -> String {
    let Some(frag_at) = wgsl.find("@fragment") else {
        return wgsl.to_string();
    };
    let Some(fn_rel) = wgsl[frag_at..].find("fn main") else {
        return wgsl.to_string();
    };
    let fn_at = frag_at + fn_rel;
    let name_at = fn_at + "fn ".len();
    let after_name = &wgsl[name_at + "main".len()..];
    // `main` must be a whole identifier (not `main2` etc.).
    if after_name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return wgsl.to_string();
    }
    let Some(open_rel) = after_name.find('(') else {
        return wgsl.to_string();
    };
    let open_at = name_at + "main".len() + open_rel;
    // Matching close paren of the parameter list (depth scan; generated
    // WGSL parameter lists contain no string literals).
    let bytes = wgsl.as_bytes();
    let (mut depth, mut close_at) = (0i32, None);
    for (i, &b) in bytes.iter().enumerate().skip(open_at) {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    close_at = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close_at) = close_at else {
        return wgsl.to_string();
    };
    // Return type must be a single vec4 location output.
    let ret = wgsl[close_at + 1..].split('{').next().unwrap_or("");
    if !ret.contains("vec4") {
        return wgsl.to_string();
    }
    let params = &wgsl[open_at + 1..close_at];
    // Parameter names: the identifier before each top-level `:`.
    let mut names: Vec<String> = Vec::new();
    {
        let mut depth = 0i32;
        let mut piece_start = 0usize;
        let mut pieces: Vec<&str> = Vec::new();
        for (i, c) in params.char_indices() {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    pieces.push(&params[piece_start..i]);
                    piece_start = i + 1;
                }
                _ => {}
            }
        }
        pieces.push(&params[piece_start..]);
        for piece in pieces {
            let piece = piece.trim();
            if piece.is_empty() {
                continue;
            }
            let Some(colon) = piece.find(':') else {
                return wgsl.to_string();
            };
            // Strip leading `@attribute(...)` groups from the name side.
            let mut head = piece[..colon].trim();
            while let Some(stripped) = head.strip_prefix('@') {
                match stripped.find(|c: char| c.is_ascii_alphabetic() || c == '_') {
                    Some(at) => {
                        // Skip the attribute name and any `(...)` arguments.
                        let rest = &stripped[at..];
                        let name_end = rest
                            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                            .unwrap_or(rest.len());
                        let mut tail = rest[name_end..].trim_start();
                        if let Some(args) = tail.strip_prefix('(') {
                            // The stripped `(` is already consumed, so
                            // its matching `)` closes depth 1 -> 0.
                            let mut d = 1i32;
                            let mut consumed = None;
                            for (i, c) in args.char_indices() {
                                match c {
                                    '(' => d += 1,
                                    ')' => {
                                        d -= 1;
                                        if d == 0 {
                                            consumed = Some(i);
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            let Some(c) = consumed else {
                                return wgsl.to_string();
                            };
                            tail = args[c + 1..].trim_start();
                        }
                        head = tail;
                    }
                    None => return wgsl.to_string(),
                }
            }
            let name_end = head
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(head.len());
            let name = &head[..name_end];
            if name.is_empty()
                || !name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            {
                return wgsl.to_string();
            }
            names.push(name.to_string());
        }
    }
    let mut out = String::with_capacity(wgsl.len() + 512);
    out.push_str(&wgsl[..name_at]);
    out.push_str("tp_main_clamped_impl");
    out.push_str(&wgsl[name_at + "main".len()..]);
    let fmt_bound = |v: f32| {
        if v.fract() == 0.0 && v.is_finite() && v.abs() < 1e15 {
            format!("{v:.1}")
        } else {
            format!("{v}")
        }
    };
    out.push_str(&format!(
        "\n@fragment\nfn main({params}) -> @location(0) vec4<f32> {{\n    let tp_c = tp_main_clamped_impl({});\n    let tp_rgb = clamp(tp_c.rgb, vec3<f32>({}), vec3<f32>({}));\n    let tp_safe = select(vec3<f32>(0.0), tp_rgb, tp_c.rgb == tp_c.rgb);\n    let tp_a_nan = select(0.0, tp_c.a, tp_c.a == tp_c.a);\n    let tp_a = clamp(tp_a_nan, 0.0, 1.0);\n    return vec4<f32>(tp_safe, tp_a);\n}}\n",
        names.join(", "),
        fmt_bound(src_min),
        fmt_bound(src_max),
    ));
    out
}

/// Translates via [`translate_we_shader_pair`] and creates the two `wgpu::ShaderModule`s.
pub fn compile_we_shader_pair(
    device: &wgpu::Device,
    label: &str,
    raw_vert_preprocessed: &str,
    raw_frag_preprocessed: &str,
    blend_src_min: f32,
    blend_src_max: f32,
) -> Result<CompiledWeShaderPair, String> {
    let translated = translate_we_shader_pair(label, raw_vert_preprocessed, raw_frag_preprocessed)
        .inspect_err(|e| {
            // Debug aid: `TRUONGPAPER_DUMP_FAILED_SHADERS=<dir>` keeps the preprocessed sources
            // of every shader that failed to translate.
            if let Ok(dir) = std::env::var("TRUONGPAPER_DUMP_FAILED_SHADERS") {
                let stem: String = label
                    .chars()
                    .map(|c| if c.is_alphanumeric() { c } else { '_' })
                    .collect();
                let base = std::path::Path::new(&dir).join(format!(
                    "{stem}-{:08x}",
                    raw_frag_preprocessed.len() ^ (raw_vert_preprocessed.len() << 12)
                ));
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::write(base.with_extension("vert"), raw_vert_preprocessed);
                let _ = std::fs::write(base.with_extension("frag"), raw_frag_preprocessed);
                let _ = std::fs::write(base.with_extension("err"), e);
            }
        })?;

    // Debug aid: `TRUONGPAPER_DUMP_WGSL=<dir>` keeps the translated WGSL of every shader.
    if let Ok(dir) = std::env::var("TRUONGPAPER_DUMP_WGSL") {
        let stem: String = label
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '_' })
            .collect();
        let _ = std::fs::create_dir_all(&dir);
        let base = std::path::Path::new(&dir).join(stem);
        let _ = std::fs::write(base.with_extension("vert.wgsl"), &translated.vertex_wgsl);
        let _ = std::fs::write(base.with_extension("frag.wgsl"), &translated.fragment_wgsl);
    }

    let vertex_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(&format!("{label}_vert")),
        source: wgpu::ShaderSource::Wgsl(translated.vertex_wgsl.into()),
    });

    let fragment_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(&format!("{label}_frag")),
        source: wgpu::ShaderSource::Wgsl(
            wrap_fragment_output_clamp(&translated.fragment_wgsl, blend_src_min, blend_src_max)
                .into(),
        ),
    });

    Ok(CompiledWeShaderPair {
        vertex_module,
        fragment_module,
        uniform_fields: translated.uniform_fields,
        uniform_buffer_size: translated.uniform_buffer_size,
    })
}

/// Suffix of the `texture2D` half of a split WE `sampler2D` (set 1, binding N).
pub const WE_TEXTURE_SUFFIX: &str = "_WeTex";
/// Suffix of the `sampler` half of a split WE `sampler2D` (set 1, binding N + 8).
pub const WE_SAMPLER_SUFFIX: &str = "_WeSmp";
/// Binding offset of the `sampler` half of `g_TextureN` within set 1.
pub const WE_SAMPLER_BINDING_OFFSET: u32 = 8;
/// First set-1 binding for a sampler that is not `g_Texture0`..`g_Texture7`. Bindings
/// 0..=7 are the standard textures and 8..=15 their samplers, so extras start at 16:
/// a nonstandard name must never alias slot 0's bindings. Extras advance by
/// [`WE_EXTRA_BINDING_STRIDE`] (texture at `16 + i*16`, its sampler half 8 later), so
/// the 9th extra's texture can never land on an earlier extra's sampler binding.
/// The bind-group layout is built from the reflected slots, so these bindings are free
/// unless a shader declares implausibly many extra samplers, which wgpu validation rejects.
pub const WE_EXTRA_TEXTURE_BINDING_BASE: u32 = 16;
/// Binding stride between consecutive extra samplers (texture + sampler + slack).
pub const WE_EXTRA_BINDING_STRIDE: u32 = 16;

/// Deterministic set-1 slots for every sampler name in `sources` that is not
/// `g_Texture0`..`g_Texture7`, assigned from [`WE_EXTRA_TEXTURE_BINDING_BASE`] in sorted
/// name order (so both stages agree regardless of declaration order).
/// Declarator names of a `uniform sampler2D ...;` line, whitespace-flexible
/// (`uniform\tsampler2D    g_Foo , g_Bar[2];` parses). This is the one parser shared
/// by the binding emitter, the extra-slot allocation and the scene reflect pass:
/// requiring the exact `"uniform sampler2D "` prefix in one place while the emitter
/// trimmed first made a tab-aligned declaration emit at an extra slot that the
/// reflect pass never reported (and vice versa).
/// The declaration text after a `uniform` keyword on a trimmed line, whitespace-flexible
/// (`uniform\tsampler2D ...` and `uniform  vec4 ...` both parse). Shared by the UBO scan,
/// the sampler hoisting and the comment-metadata parse so a tab-aligned declaration is
/// seen by all three identically.
/// Text after any balanced `layout(...)` prefixes on `s` (repeated,
/// whitespace-flexible: `layout(location = 0) layout(binding = 1) …`).
/// A `layout(...)` with no closing paren is left in place.
fn skip_layout_prefix(s: &str) -> &str {
    let mut rest = s.trim_start();
    loop {
        let Some(after_layout) = rest.strip_prefix("layout") else {
            return rest;
        };
        let after = after_layout.trim_start();
        if !after.starts_with('(') {
            return rest;
        }
        let Some(close) = matching_close_after(after.as_bytes(), 0, b'(', b')') else {
            return rest;
        };
        rest = after[close + 1..].trim_start();
    }
}

fn uniform_decl_rest(trimmed: &str) -> Option<&str> {
    // A precision qualifier may precede the storage qualifier
    // (`highp uniform float …`) or sit between it and the type
    // (`uniform highp sampler2D …`); skip either spelling so the type token
    // every caller splits on is the real type, not `highp`. A balanced
    // `layout(...)` prefix may sit on either side of `uniform` too
    // (`layout(binding = 0) uniform sampler2D …`,
    // `uniform layout(binding = 0) sampler2D …`): skip it the same way so
    // sampler-start consumers keying off the type token see the type.
    fn skip_qualifiers(mut rest: &str) -> &str {
        loop {
            let next = skip_layout_prefix(strip_precision_qualifiers(rest.trim_start()));
            if next.len() == rest.trim_start().len() {
                return next;
            }
            rest = next;
        }
    }
    let rest = skip_qualifiers(trimmed);
    let rest = decl_keyword_rest(rest, "uniform")?;
    Some(skip_qualifiers(rest))
}

/// Whether comment-stripped `code` ends with an unterminated `uniform`
/// starter segment (the segment after the last `;`, or the whole text
/// when there is none): `uniform vec4 g_A,` and mid-line
/// `float g = 1.0; uniform vec4 g_A,` both qualify, a terminated
/// `…;` does not. The shared joining test for wrapped uniform lines —
/// a starter preceded by another statement on the same line used to
/// never join, losing every continuation declarator.
fn unterminated_uniform_start(code: &str) -> bool {
    // Segment after the last `;` *or* `}`: a starter following a function
    // body on the same line (`void m(){} uniform vec4 …`) sits after the
    // brace, not after any semicolon.
    let seg = code.rsplit([';', '}']).next().unwrap_or(code).trim();
    if seg.is_empty() {
        return false;
    }
    if uniform_decl_rest(seg).is_some() {
        return true;
    }
    // Bare-keyword starter (`uniform`, `highp uniform` alone on a line):
    // the declaration continues on the next line, and `uniform_decl_rest`
    // needs trailing whitespace the lone keyword does not have.
    let mut toks = seg.split_whitespace();
    let mut last = "";
    let mut bare_uniform = true;
    for tok in &mut toks {
        if matches!(tok, "highp" | "mediump" | "lowp") {
            continue;
        }
        if tok != "uniform" || !last.is_empty() {
            bare_uniform = false;
            break;
        }
        last = tok;
    }
    bare_uniform && last == "uniform"
}

/// Whether comment-stripped `code` ends with an unterminated global
/// `const int` starter segment (segment after the last `;`/`}`, like
/// [`unterminated_uniform_start`]): `const int N = 4,` and mid-line
/// `float g = 1.0; const int A = 1,` both qualify, a terminated `…;`
/// does not. The joining test for wrapped `const int` lines in the
/// 450 rewrite: the needed-const stripper only saw the first physical
/// line, so a needed declarator on a continuation line kept its
/// original declaration (duplicate with the re-emitted copy) and a
/// needed first declarator orphaned its continuation as a bare
/// `A = 1;`.
fn unterminated_const_int_start(code: &str) -> bool {
    let seg = code.rsplit([';', '}']).next().unwrap_or(code).trim();
    if seg.is_empty() {
        return false;
    }
    if const_int_decl_rest(seg).is_some() {
        return true;
    }
    // Bare-head starter (`const`, `const int`, `static const` alone on
    // a line): `const_int_decl_rest` needs whitespace after `int`.
    seg.split_whitespace().all(|tok| {
        matches!(
            tok,
            "highp" | "mediump" | "lowp" | "static" | "const" | "int"
        )
    }) && seg.split_whitespace().any(|tok| tok == "const")
}

/// Whether `ty` is an opaque sampler/image type that can never live in the
/// std140 UBO: `sampler*`/`isampler*`/`usampler*` (incl. `samplerCube`,
/// `sampler3D`, shadow and array variants), `image*`/`iimage*`/`uimage*`
/// storage types, and separated `texture*` types.
fn is_opaque_sampler_or_image_type(ty: &str) -> bool {
    ty.starts_with("sampler")
        || ty.starts_with("isampler")
        || ty.starts_with("usampler")
        || ty.starts_with("image")
        || ty.starts_with("iimage")
        || ty.starts_with("uimage")
        || ty.starts_with("texture")
}

/// Column count of a matrix type spelling (`mat3`, `mat2x4`, HLSL
/// `float4x4`); 1 for non-matrix types. A matrix declarator occupies one
/// attribute/varying location per column.
fn matrix_columns(ty: &str) -> u32 {
    let ty = ty.trim();
    for mat_prefix in ["mat", "imat", "umat", "bmat"] {
        if let Some(rest) = ty.strip_prefix(mat_prefix) {
            if let Some(d) = rest.chars().next().and_then(|c| c.to_digit(10)) {
                return d;
            }
        }
    }
    for prefix in ["float", "int", "uint", "bool"] {
        if let Some(rest) = ty.strip_prefix(prefix) {
            if let Some((cols, _rows)) = rest.split_once('x') {
                if let Ok(n) = cols.parse::<u32>() {
                    if (1..=4).contains(&n) && ty.len() == prefix.len() + cols.len() + 2 {
                        return n;
                    }
                }
            }
        }
    }
    if let Some(rest) = ty.strip_prefix("float") {
        if let Some((cols, rows)) = rest.split_once('x') {
            if cols.len() == 1 && rows.len() == 1 {
                if let Ok(n) = cols.parse::<u32>() {
                    if (1..=4).contains(&n) {
                        return n;
                    }
                }
            }
        }
    }
    1
}

/// Declaration text after a keyword on a trimmed line, whitespace-flexible
/// (`uniform\tsampler2D`, `attribute  vec4`, `varying\tvec2` all parse).
/// Shared by the sampler hoisting, the `attribute`/`varying` conversion in
/// the GLSL 450 upgrade and the uniform scans, so no call site can drift
/// back to a literal single-space prefix.
/// Text after an `attribute`/`in` attribute keyword (vertex stage:
/// `in` declarations are attributes there).
fn attribute_keyword_rest<'a>(s: &'a str) -> Option<&'a str> {
    // `layout(…)` may lead the declaration or follow the keyword
    // (`layout(location = 0) attribute vec4 a`, `in layout(...) vec4 a`):
    // skip it on both sides like `uniform_decl_rest`.
    let after_kw = decl_keyword_rest(skip_layout_prefix(s.trim_start()), "attribute")
        .or_else(|| decl_keyword_rest(skip_layout_prefix(s.trim_start()), "in"))?;
    Some(skip_layout_prefix(after_kw))
}

fn decl_keyword_rest<'a>(trimmed: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = trimmed.strip_prefix(keyword)?;
    rest.starts_with(char::is_whitespace)
        .then(|| rest.trim_start())
}

/// Whether `code` starts a wrapped declaration with one of `keywords`
/// after any leading precision/interpolation qualifiers — the shared
/// joining rule for the GLSL-450 rewrite and `attribute_declarations`
/// reflection, so both advance locations identically for every wrap
/// shape: after a comma (`varying vec4 a,\n b;`), after the type
/// (`varying vec4\n v;`, `in mat4\n m;`), after the keyword/qualifiers
/// only (`in\n mat4 m;`), and prefixed (`flat in vec4\n v;`,
/// `highp attribute vec4\n a;`). A qualifier-only line also starts one
/// (`flat\n in vec4 …`). Complete declarations (containing `;`) never
/// start a wrap.
fn wrapped_decl_starter(code: &str, keywords: &[&str]) -> bool {
    // `layout(…)` may sit AFTER a qualifier too (`flat layout(location = 0)
    // in vec4 …`, `highp layout(…) attribute …`): strip layout and
    // qualifiers alternately until neither moves, or the layout token
    // read as the first non-qualifier and the wrap never joined. `static`
    // is a qualifier here as well, so `static const int …` (the
    // `collect_global_const_ints` head) joins its continuation lines.
    fn is_wrap_qualifier(tok: &str) -> bool {
        matches!(
            tok,
            "highp"
                | "mediump"
                | "lowp"
                | "flat"
                | "smooth"
                | "centroid"
                | "noperspective"
                | "sample"
                | "invariant"
                | "static"
        )
    }
    let original_empty = code.trim().is_empty();
    let mut code = code.trim();
    let mut consumed_qualifier = false;
    loop {
        let after_layout = skip_layout_prefix(code);
        if after_layout.len() < code.len() {
            code = after_layout;
            continue;
        }
        let first = code.split_whitespace().next().unwrap_or("");
        if is_wrap_qualifier(first) {
            consumed_qualifier = true;
            code = code[first.len()..].trim_start();
            continue;
        }
        break;
    }
    if original_empty || code.contains(';') {
        return false;
    }
    if code.is_empty() {
        // Qualifier-only line (`flat`, `static`): the wrapped declaration
        // follows on the next line, so it still starts a wrap. A truly
        // empty (or layout-only) line does not.
        return consumed_qualifier;
    }
    let tok = code.split_whitespace().next().unwrap_or("");
    keywords.contains(&tok)
}

/// Text after a `#keyword` directive on a trimmed line, allowing
/// optional whitespace between `#` and the keyword (`# define`,
/// `#include`, `# require`): literal `#define`/`#include` prefixes
/// silently missed those spellings at every site that used one.
fn directive_rest<'a>(trimmed: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = trimmed.strip_prefix('#')?.trim_start();
    let after = rest.strip_prefix(keyword)?;
    if after.is_empty() || !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
        Some(after)
    } else {
        None
    }
}

/// The directive keyword word of a trimmed `#...` line (`#if`,
/// `# define` -> `"define"`), if any.
fn directive_keyword(trimmed: &str) -> Option<&str> {
    let rest = trimmed.strip_prefix('#')?.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    (!rest[..end].is_empty()).then_some(&rest[..end])
}

/// `(type, declarator names)` of a uniform sampler-family declaration
/// (`uniform [precision] <sampler-type> <names>;`), whitespace- and
/// precision-flexible. `image*` storage types are not sampler-family here:
/// they have no separated texture/sampler split.
fn uniform_sampler_declarators(line: &str) -> Option<(String, Vec<String>)> {
    // Strip comments before parsing/filtering names: a trailing block
    // comment (`g_T /* note */;`) otherwise made the declarator name fail
    // the identifier filter and the sampler lost its slot. Comments are
    // blanked to spaces (byte length preserved), tokens stay aligned.
    let cleaned = strip_comments(line);
    let rest = uniform_decl_rest(cleaned.trim())?;
    let ty = rest.split_whitespace().next()?;
    if !(ty.starts_with("sampler") && ty != "sampler"
        || ty.starts_with("isampler")
        || ty.starts_with("usampler"))
    {
        return None;
    }
    let rest = rest[ty.len()..].trim_start();
    if rest.is_empty() {
        return None;
    }
    let decl = rest.split("//").next().unwrap_or(rest).trim();
    // Stop at the first statement boundary: names past a `;`/`}` belong
    // to the next same-line declaration, not this one (the scan used to
    // return garbage/empty across the boundary).
    let decl = decl.split([';', '}']).next().unwrap_or(decl).trim();
    if decl.is_empty() {
        return None;
    }
    let names = split_top_level_commas(decl)
        .iter()
        .filter_map(|segment| {
            let name = segment
                .trim()
                .split(['[', '='])
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches(',');
            is_ident(name).then(|| name.to_string())
        })
        .collect();
    Some((ty.to_string(), names))
}

/// Separated texture type for a sampler-family type (`samplerCube` →
/// `textureCube`, `isampler2D` → `itexture2D`, `usampler3D` → `utexture3D`).
fn separated_texture_type(ty: &str) -> Option<String> {
    let (prefix, rest) = if let Some(r) = ty.strip_prefix("isampler") {
        ("i", r)
    } else if let Some(r) = ty.strip_prefix("usampler") {
        ("u", r)
    } else if let Some(r) = ty.strip_prefix("sampler") {
        ("", r)
    } else {
        return None;
    };
    if rest.is_empty() {
        return None;
    }
    Some(format!("{prefix}texture{rest}"))
}

pub fn sampler2d_declarator_names(line: &str) -> Option<Vec<String>> {
    let (ty, names) = uniform_sampler_declarators(line)?;
    (ty == "sampler2D").then_some(names)
}

/// `(location, type, name)` per `attribute` declarator of a vertex
/// source, mirroring the GLSL-450 rewrite's attribute branch exactly:
/// precision prefixes (tab/space-flexible), grouped declarators and
/// same-line remainders each advance the location by
/// array-length × matrix-columns slots. Shared with the pipeline
/// reflection in `scene_renderer`, whose old single-declaration
/// ordinal scan missed/wrongly located `a_Position`/`a_TexCoord`
/// whenever precision, grouping, or a matrix/array preceded them.
/// Modern vertex `in` declarations are attributes too (the rewrite
/// assigns them locations the same way), so both keywords are
/// accepted here — this scan only ever runs on vertex sources.
pub(crate) fn attribute_declarations(src: &str) -> Vec<(u32, String, String)> {
    // Array lengths resolve through the same per-stage environment
    // the rewrite sizes with: `#define`s plus clean global
    // `const int`s (a `const int N` sized attribute advanced the
    // rewrite's locations by N but reflected 1 here).
    let mut int_defines = collect_int_defines(&[src]);
    let (const_ints, _) = collect_global_const_ints(&[src], &int_defines);
    for (name, value) in const_ints {
        if value >= 0 {
            int_defines.entry(name).or_insert(value as usize);
        }
    }
    let attr_keyword_rest = attribute_keyword_rest;
    let mut out: Vec<(u32, String, String)> = Vec::new();
    let mut attr_loc = 0u32;
    let mut pending: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    // Directive-break resume (like the 450 rewrite's `join_resume`): a
    // wrapped attribute declaration interrupted by a `#…` line stops
    // joining at the directive (the directive text must never fold
    // into the declarator list), and the first fresh line after the
    // directive (or after the `#endif` closing an intervening
    // conditional) resumes with the type-only prefix prepended, so
    // post-directive declarators keep their reflected locations.
    let mut resume_prefix: Option<String> = None;
    let mut resume_armed = false;
    let mut resume_cond_depth = 0i32;
    // Open resumed segment (see the 450 rewrite): branch directives
    // arm the saved prefix for every branch segment.
    let mut resume_segment_open = false;
    // Scan the comment-stripped source: the per-line `//` split below
    // missed declarations led by a `/* … */` block comment (the
    // comment text read as the line head and the starter test failed).
    let stripped_src = strip_comments(src);
    let mut lines = stripped_src.lines();
    while let Some(line) = lines.next() {
        pending.push_back(line.to_string());
        while let Some(text) = pending.pop_front() {
            let mut text = text;
            // Directive-break resume state (see `resume_prefix` above):
            // a directive line advances the resume state; the first
            // fresh line once armed (after a non-conditional directive
            // or the `#endif` closing an intervening conditional)
            // resumes the broken declaration with its type prefix.
            // Branch-arming resume (mirrors the 450 rewrite): the saved
            // prefix is cloned into every branch segment, never taken.
            let mut resume_applied = false;
            if resume_prefix.is_some() && text.trim_start().starts_with('#') {
                match directive_keyword(text.trim()) {
                    Some("if" | "ifdef" | "ifndef") => {
                        resume_cond_depth += 1;
                        if resume_segment_open {
                            resume_armed = true;
                        }
                        resume_segment_open = false;
                    }
                    Some("elif" | "else") => {
                        resume_armed = true;
                        resume_segment_open = false;
                    }
                    Some("endif") => {
                        if resume_cond_depth > 0 {
                            resume_cond_depth -= 1;
                        }
                        if resume_segment_open || resume_cond_depth == 0 {
                            resume_armed = true;
                        }
                        resume_segment_open = false;
                    }
                    _ => {
                        if resume_segment_open || resume_cond_depth == 0 {
                            resume_armed = true;
                        }
                    }
                }
            } else if resume_prefix.is_some() && resume_armed {
                if let Some(prefix) = resume_prefix.clone() {
                    text = format!("{prefix}{text}");
                    resume_applied = true;
                    resume_segment_open = true;
                    resume_armed = false;
                }
            }
            // Wrapped attribute declarations (`attribute vec4 a_P,\n
            // a_T;`) join their continuation lines here exactly like
            // the 450 rewrite, so continuation declarators get slots
            // instead of being missed by reflection. The trailing `//`
            // comment is stripped first (mirroring the rewrite): a `;`
            // inside it suppressed the starter test, and joining past
            // it reflected the continuation as a `//` declarator.
            let mut joined_text = text.split("//").next().unwrap_or(&text).trim().to_string();
            {
                // Shared joining rule with the 450 rewrite (every wrap
                // shape, `in` included) so reflected locations advance
                // exactly as the rewrite's do. The starter test runs on
                // the statement-boundary TAIL segment (after the last
                // `;`/`}`), not the whole line: a same-line preceding
                // statement (`float g; attribute vec4 a,`) suppressed
                // the whole-line test and orphaned the continuation.
                // Only a brace-balanced prefix joins — an attribute
                // inside a function body is not a global declaration.
                let tail_start = joined_text.rfind([';', '}']).map_or(0, |at| at + 1);
                let balanced = joined_text[..tail_start].matches('{').count()
                    == joined_text[..tail_start].matches('}').count();
                if balanced
                    && wrapped_decl_starter(joined_text[tail_start..].trim(), &["attribute", "in"])
                {
                    // Directive break: a `#…` continuation line never
                    // folds into the declarator list. Stop joining here
                    // (the pre-directive declarators still declare
                    // below), hand the directive back to the queue in
                    // source order, and arm the resume prefix for the
                    // first line after it. While a resume is pending,
                    // same-line chunks of THIS text must not pull fresh
                    // physical lines either (the directive sits ahead
                    // of them in the queue).
                    while !(resume_prefix.is_some() && !resume_applied)
                        && !joined_text[tail_start..].contains(';')
                    {
                        match lines.next() {
                            Some(cont) => {
                                if cont.trim_start().starts_with('#') {
                                    let full = resumed_decl_prefix(&joined_text)
                                        .unwrap_or_else(|| joined_text.clone());
                                    let seg_start = full.rfind([';', '}']).map_or(0, |at| at + 1);
                                    resume_prefix = Some(full[seg_start..].to_string());
                                    resume_armed = false;
                                    resume_segment_open = true;
                                    resume_cond_depth = 0;
                                    pending.push_back(cont.to_string());
                                    break;
                                }
                                joined_text.push(' ');
                                joined_text
                                    .push_str(cont.split("//").next().unwrap_or(cont).trim());
                            }
                            None => break,
                        }
                    }
                }
            }
            // A resumed segment that terminated closes (mirrors the 450
            // rewrite): at depth 0 the saved prefix is dropped, inside
            // a branch it is kept for the alternative branches.
            if resume_applied && joined_text.contains(';') {
                resume_segment_open = false;
                resume_armed = false;
                if resume_cond_depth == 0 {
                    resume_prefix = None;
                }
            }
            let t = joined_text.trim();
            // Same-line statement split (mirroring the 450 rewrite): an
            // attribute after a completed same-line statement
            // (`float g; attribute vec4 a;`) never matched the
            // whole-line keyword check below, so reflection missed it
            // (and every later location) even though the rewrite
            // assigns it one. Split at `;` AND `}` boundaries segment-wise
            // (brace-balanced prefixes only, so a function-body
            // `attribute` is not lifted out): an attribute between two
            // closing braces (`void m(){} attribute vec4 a_P; void
            // main(){}`) sits in the segment after the FIRST `}`, which
            // a last-`}` tail parse missed entirely.
            let midline_attr = {
                let mut found = false;
                let mut seg_start = 0usize;
                for seg in t.split([';', '}']) {
                    if seg_start > 0 {
                        let prefix = &t[..seg_start];
                        if prefix.matches('{').count() == prefix.matches('}').count() {
                            let mut rest = seg.trim();
                            // Qualifiers and `layout(…)` interleave in
                            // any order mid-line too (`layout(…) highp
                            // attribute …`, `highp layout(…) attribute
                            // …`): alternate both skips in one loop, or
                            // the scan stops at whichever comes second
                            // and the attribute falls through unlocated.
                            loop {
                                let after_layout = skip_layout_prefix(rest);
                                if after_layout.len() < rest.trim_start().len() {
                                    rest = after_layout;
                                    continue;
                                }
                                let first = rest.split_whitespace().next().unwrap_or("");
                                if matches!(
                                    first,
                                    "highp"
                                        | "mediump"
                                        | "lowp"
                                        | "flat"
                                        | "smooth"
                                        | "centroid"
                                        | "noperspective"
                                        | "sample"
                                        | "invariant"
                                ) && rest.len() > first.len()
                                {
                                    rest = rest[first.len()..].trim_start();
                                } else {
                                    break;
                                }
                            }
                            let first = rest.split_whitespace().next().unwrap_or("");
                            if (first == "attribute" || first == "in")
                                && rest.split_whitespace().count() >= 2
                            {
                                found = true;
                                break;
                            }
                        }
                    }
                    seg_start += seg.len() + 1;
                }
                found
            };
            if midline_attr {
                // Requeue split at BOTH `;` and `}` boundaries (in order):
                // a `;`-only split kept `void m(){} attribute …` in one
                // chunk whose whole-line check still misses the attribute.
                let mut chunks: Vec<&str> = Vec::new();
                let mut chunk_start = 0usize;
                for (i, c) in t.char_indices() {
                    if c == ';' || c == '}' {
                        chunks.push(&t[chunk_start..=i]);
                        chunk_start = i + c.len_utf8();
                    }
                }
                if chunk_start < t.len() {
                    chunks.push(&t[chunk_start..]);
                }
                for chunk in chunks.into_iter().rev() {
                    pending.push_front(chunk.to_string());
                }
                continue;
            }
            // Precision qualifiers may precede the keyword, as in the
            // translator's `attr_input` strip — interleaved with
            // `layout(…)` prefixes in any order (`layout(…) highp in …`,
            // `flat layout(…) in …`), mirroring the 450 rewrite's
            // `attr_input` loop, or the qualifier strip stops at the
            // layout token and the attribute falls through unlocated.
            let mut r = t;
            loop {
                let after_layout = skip_layout_prefix(r);
                if after_layout.len() < r.trim_start().len() {
                    r = after_layout;
                    continue;
                }
                let first = r.split_whitespace().next().unwrap_or("");
                if matches!(
                    first,
                    "highp"
                        | "mediump"
                        | "lowp"
                        | "flat"
                        | "smooth"
                        | "centroid"
                        | "noperspective"
                        | "sample"
                        | "invariant"
                ) && r.len() > first.len()
                {
                    r = r[first.len()..].trim_start();
                } else {
                    break;
                }
            }
            let rest_opt = attr_keyword_rest(r).or_else(|| {
                // Segment-aware fallback: an attribute after a balanced
                // same-line `}` (`void m() {} attribute vec4 a;`) never
                // starts the logical line, so the whole-line check
                // above missed it. Parse tails after each `}` from the
                // FIRST one (brace-balanced prefix only): the old
                // last-`}` tail missed an attribute between two `}`s
                // (`void m(){} attribute vec4 a_P; void main(){}`),
                // whose segment follows the first `}`.
                let mut found: Option<&str> = None;
                for (at, _) in t.match_indices('}') {
                    let prefix = &t[..=at];
                    if prefix.matches('{').count() != prefix.matches('}').count() {
                        continue;
                    }
                    let mut tail = t[at + 1..].trim();
                    // The tail is only the first statement segment.
                    if let Some(semi) = tail.find(';') {
                        tail = &tail[..semi];
                    }
                    loop {
                        let after_layout = skip_layout_prefix(tail);
                        if after_layout.len() < tail.trim_start().len() {
                            tail = after_layout;
                            continue;
                        }
                        let first = tail.split_whitespace().next().unwrap_or("");
                        if matches!(
                            first,
                            "highp"
                                | "mediump"
                                | "lowp"
                                | "flat"
                                | "smooth"
                                | "centroid"
                                | "noperspective"
                                | "sample"
                                | "invariant"
                        ) && tail.len() > first.len()
                        {
                            tail = tail[first.len()..].trim_start();
                        } else {
                            break;
                        }
                    }
                    if let Some(rest) = attr_keyword_rest(tail) {
                        found = Some(rest);
                        break;
                    }
                }
                found
            });
            let Some(rest) = rest_opt else {
                continue;
            };
            let (decl_rest, remainder) = match rest.find(';') {
                Some(p) => (&rest[..=p], rest[p + 1..].trim_start()),
                None => (rest, ""),
            };
            if !remainder.is_empty() {
                pending.push_front(remainder.to_string());
            }
            // Type token, skipping the qualifiers the translator's
            // slot computation skips (interleaved `layout(…)` too,
            // like the 450 rewrite's type-token loop).
            let mut attr_rest = decl_rest;
            loop {
                let after_layout = skip_layout_prefix(attr_rest);
                if after_layout.len() < attr_rest.trim_start().len() {
                    attr_rest = after_layout;
                    continue;
                }
                let first = attr_rest.split_whitespace().next().unwrap_or("");
                if matches!(
                    first,
                    "highp"
                        | "mediump"
                        | "lowp"
                        | "flat"
                        | "smooth"
                        | "centroid"
                        | "noperspective"
                        | "sample"
                        | "invariant"
                ) && attr_rest.len() > first.len()
                {
                    attr_rest = attr_rest[first.len()..].trim_start();
                } else {
                    break;
                }
            }
            let mut parts = attr_rest.splitn(2, char::is_whitespace);
            let ty = parts.next().unwrap_or("");
            if ty.is_empty() {
                continue;
            }
            let cols = matrix_columns(ty);
            let declarators = parts.next().unwrap_or("").trim_end_matches(';');
            for segment in split_top_level_commas(declarators) {
                // Empty trailing segment (a directive-broken declarator
                // list ends in a comma): no declarator, no slot — the
                // resumed declarators continue at the next location
                // (mirroring the varying branch's empty-skip).
                if segment.trim().is_empty() {
                    continue;
                }
                let len = bracket_total_count_u32(segment, &int_defines).max(1);
                let slots = len.saturating_mul(cols).max(1);
                let name = segment
                    .trim()
                    .split(['[', '='])
                    .next()
                    .unwrap_or("")
                    .trim()
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if !name.is_empty() {
                    out.push((attr_loc, ty.to_string(), name.to_string()));
                }
                attr_loc = attr_loc.saturating_add(slots);
            }
        }
    }
    out
}

pub fn we_extra_sampler_slots(sources: &[&str]) -> HashMap<String, u32> {
    let mut names: Vec<String> = Vec::new();
    for src in sources {
        // Joined uniform lines (like the 450 rewrite): a wrapped grouped
        // sampler declaration's continuation declarators must get slots
        // too, or they fell back to a colliding default binding.
        for line in joined_uniform_lines(src) {
            // Strip comments before the segment split and the name
            // filter: a trailing block comment on a declarator
            // (`g_T /* note */;`) otherwise filtered the name out (and a
            // `;` inside a comment split the declaration early).
            let cleaned = strip_comments(&line);
            let line = cleaned.as_str();
            // Split at `;` (and `}`) first: a second sampler
            // declaration sharing the line (`uniform sampler2D a;
            // uniform sampler2D b;`, or after a same-line `}`:
            // `void m(){} uniform sampler2D b;`) otherwise got no
            // extra slot (default binding 16, duplicating/missing).
            for segment in line.split([';', '}']) {
                // Every sampler-family uniform (2D, Cube, 3D, integer and shadow
                // variants alike) gets a deterministic extra slot: they all take
                // the separated texture/sampler split in `upgrade_to_naga_glsl450`.
                let declared = match uniform_sampler_declarators(segment) {
                    Some((_, names)) => names,
                    None => continue,
                };
                for name in declared {
                    let standard = (0..8).any(|s| name == format!("g_Texture{s}"));
                    if !standard && !names.iter().any(|n| n == &name) {
                        names.push(name);
                    }
                }
            }
        }
    }
    names.sort();
    names
        .into_iter()
        .enumerate()
        .map(|(i, n)| {
            (
                n,
                WE_EXTRA_TEXTURE_BINDING_BASE + i as u32 * WE_EXTRA_BINDING_STRIDE,
            )
        })
        .collect()
}

/// Sequential preprocessor activity for the define/const collectors
/// below: conditional frames with tri-state branch knowledge
/// (definitely-active / possibly-active / provably-dead, plus whether
/// an earlier branch of the same conditional was definitely taken),
/// tri-state macro definedness (defined / known-undefined / unknown —
/// a never-mentioned name stays unknown, since combo defines may
/// exist outside the scanned source), and sequential int-define
/// values. Conditions are evaluated with the same
/// [`simple_preproc_cond`] activity evaluator the 450 rewrite uses;
/// `defined(X)` on an unknown-state macro is unprovable (`None`)
/// instead of reading false. A provably-dead branch contributes
/// nothing (no collected value, no varying mark, no macro state
/// change); a definitely-active branch behaves like depth 0.
struct CondActivity {
    frames: Vec<CondFrame>,
    defined: HashSet<String>,
    known_undefined: HashSet<String>,
    int_values: HashMap<String, i64>,
}

struct CondFrame {
    parent_collect: bool,
    parent_definite: bool,
    collect: bool,
    definite: bool,
    taken: Option<bool>,
}

impl CondActivity {
    fn new() -> Self {
        Self {
            frames: Vec::new(),
            defined: HashSet::new(),
            known_undefined: HashSet::new(),
            int_values: HashMap::new(),
        }
    }

    fn possibly_active(&self) -> bool {
        self.frames.iter().all(|f| f.collect)
    }

    fn definitely_active(&self) -> bool {
        self.frames.iter().all(|f| f.definite)
    }

    fn definedness(&self, name: &str) -> Option<bool> {
        if self.defined.contains(name) {
            Some(true)
        } else if self.known_undefined.contains(name) {
            Some(false)
        } else {
            None
        }
    }

    fn eval_if(&self, arg: &str) -> Option<bool> {
        // `defined(X)` on an unknown-state macro is unprovable here:
        // `simple_preproc_cond` would read it as false (absent from
        // both maps), silently activating the wrong branch.
        let bytes = arg.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                if &arg[start..i] == "defined" {
                    let mut j = i;
                    while j < bytes.len() && (bytes[j].is_ascii_whitespace() || bytes[j] == b'(') {
                        j += 1;
                    }
                    let name_start = j;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    if j > name_start && self.definedness(&arg[name_start..j]).is_none() {
                        return None;
                    }
                    i = j;
                }
                continue;
            }
            i += 1;
        }
        simple_preproc_cond_with_undefined(
            arg,
            &self.defined,
            &self.int_values,
            &self.known_undefined,
        )
    }

    fn begin_conditional(&mut self, kw: &str, arg: &str) {
        // `directive_rest` leaves the leading separator in place;
        // the first-word/name reads below need the trimmed arg.
        let arg = arg.trim();
        match kw {
            "if" | "ifdef" | "ifndef" => {
                let (pc, pd) = self
                    .frames
                    .last()
                    .map(|f| (f.collect, f.definite))
                    .unwrap_or((true, true));
                let first = arg
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .next()
                    .unwrap_or("");
                let cond = match kw {
                    "ifdef" => self.definedness(first),
                    "ifndef" => self.definedness(first).map(|b| !b),
                    _ => self.eval_if(arg),
                };
                let (collect, definite, taken) = if !pc {
                    (false, false, Some(true))
                } else {
                    match cond {
                        Some(true) => (true, pd, Some(true)),
                        Some(false) => (false, false, Some(false)),
                        None => (true, false, None),
                    }
                };
                self.frames.push(CondFrame {
                    parent_collect: pc,
                    parent_definite: pd,
                    collect,
                    definite,
                    taken,
                });
            }
            "elif" => {
                let (pc, pd, taken) = match self.frames.last() {
                    Some(f) => (f.parent_collect, f.parent_definite, f.taken),
                    None => return,
                };
                let cond = self.eval_if(arg);
                if let Some(f) = self.frames.last_mut() {
                    if !pc || taken == Some(true) {
                        f.collect = false;
                        f.definite = false;
                    } else {
                        match cond {
                            Some(true) => {
                                f.collect = true;
                                f.definite = pd && taken == Some(false);
                                f.taken = Some(true);
                            }
                            Some(false) => {
                                f.collect = false;
                                f.definite = false;
                            }
                            None => {
                                f.collect = true;
                                f.definite = false;
                                f.taken = None;
                            }
                        }
                    }
                }
            }
            "else" => {
                if let Some(f) = self.frames.last_mut() {
                    if !f.parent_collect || f.taken == Some(true) {
                        f.collect = false;
                        f.definite = false;
                    } else {
                        f.collect = true;
                        f.definite = f.parent_definite && f.taken == Some(false);
                        f.taken = Some(true);
                    }
                }
            }
            "endif" => {
                self.frames.pop();
            }
            _ => {}
        }
    }

    fn note_define(&mut self, name: &str, expr: Option<&str>, definite: bool) {
        if definite {
            self.defined.insert(name.to_string());
            self.known_undefined.remove(name);
            match expr.and_then(|e| eval_int_expr(e, &self.int_values)) {
                Some(v) => {
                    self.int_values.insert(name.to_string(), v);
                }
                None => {
                    self.int_values.remove(name);
                }
            }
        } else {
            // A possibly-active define of a known-undefined name makes
            // its definedness (and any int value) unknown; a name
            // already definitely defined stays defined.
            if !self.defined.contains(name) {
                self.known_undefined.remove(name);
            }
            self.int_values.remove(name);
        }
    }

    fn note_undef(&mut self, name: &str, definite: bool) {
        if definite {
            self.defined.remove(name);
            self.known_undefined.insert(name.to_string());
            self.int_values.remove(name);
        } else if self.defined.remove(name) {
            // Possibly-undefined: definedness and int value unknown.
            self.int_values.remove(name);
        }
    }
}

/// Integer `#define NAME value` constants (parenthesised values allowed) from the
/// preprocessed sources, for resolving non-literal array lengths. The UBO block is
/// emitted before the body, so a macro length must be both looked up here and
/// re-emitted before the block (see [`upgrade_to_naga_glsl450`]).
fn collect_int_defines(sources: &[&str]) -> HashMap<String, usize> {
    // Raw `#define NAME <expr>` bodies first (the whole remainder, not just the first
    // token — `(16 * 2)` used to record 16), then constant-fold simple arithmetic.
    // Branch-aware, mirroring `collect_global_const_ints`: every expression
    // declared for a name is kept, and a name resolves only when *every*
    // expression folds to one distinct non-negative value — differing
    // values under `#if`/`#else` branches are dropped as branch-varying
    // instead of silently keeping the first branch's value. An
    // unconditional (depth-0) redefinition replaces earlier expressions
    // (last active definition wins, not first-wins), and an unconditional
    // `#undef` clears the name; a conditional `#undef` marks it varying.
    let mut raw: HashMap<String, Vec<String>> = HashMap::new();
    let mut varying: std::collections::HashSet<String> = std::collections::HashSet::new();
    for src in sources {
        // Whole-source mask (block-comment state carried across lines):
        // a commented `#define`/`#undef`/`#ifdef` must not replace or
        // clear a real definition — the old raw-line scan counted them.
        // `strip_comments` preserves newlines, so lines stay aligned.
        let masked_src = strip_comments(src);
        // Provable conditions decide activity (see `CondActivity`):
        // a define under a provably-dead branch (`#if 0`, `#ifdef X`
        // after a definite `#undef X`, …) contributes nothing, and a
        // define under a definitely-active branch replaces like an
        // unconditional one — the plain depth counter treated both
        // as conditional, dropping names whose only "variants" sat
        // in dead branches.
        let mut activity = CondActivity::new();
        for line in masked_src.lines() {
            let trimmed = line.trim();
            if let Some(kw) = directive_keyword(trimmed) {
                if matches!(kw, "if" | "ifdef" | "ifndef" | "elif" | "else" | "endif") {
                    let arg = directive_rest(trimmed, kw).unwrap_or("");
                    activity.begin_conditional(kw, arg);
                    continue;
                }
            }
            let possibly_active = activity.possibly_active();
            let definitely_active = activity.definitely_active();
            if let Some(rest) = directive_rest(trimmed, "undef") {
                if let Some(name) = rest.trim().split_whitespace().next() {
                    if is_valid_define_name(name) && possibly_active {
                        if definitely_active {
                            raw.remove(name);
                            varying.remove(name);
                        } else {
                            varying.insert(name.to_string());
                        }
                        activity.note_undef(name, definitely_active);
                    }
                }
                continue;
            }
            let Some(rest) = directive_rest(trimmed, "define") else {
                continue;
            };
            let trimmed = rest.trim_start();
            // Macro name as an identifier token (function-like
            // defines name their macro too — tracked for later
            // `#ifdef` provability even though they carry no int
            // value to collect).
            let ident_end = trimmed
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(trimmed.len());
            let ident_name = &trimmed[..ident_end];
            if ident_name.is_empty()
                || !ident_name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                || !possibly_active
            {
                continue;
            }
            let function_like = trimmed.as_bytes().get(ident_name.len()) == Some(&b'(');
            let mut seq_expr: Option<String> = None;
            if !function_like {
                let ws_name = trimmed.split_whitespace().next().unwrap_or("");
                if is_valid_define_name(ws_name) {
                    // Slice after the name in the *trimmed* remainder:
                    // `rest` still carries the whitespace after
                    // `#define`, so `rest[name.len()..]` lands
                    // mid-name whenever that leading whitespace is
                    // longer than the name is short. Strip block
                    // comments too (`#define COUNT 64 /*bands*/`
                    // failed evaluation with the comment tail
                    // attached); `strip_comments` blanks `//` tails
                    // as well.
                    let no_comments = strip_comments(&trimmed[ws_name.len()..]);
                    let expr = no_comments.trim().trim_end_matches(';').trim();
                    if !expr.is_empty() {
                        seq_expr = Some(expr.to_string());
                        if definitely_active {
                            // Last active definition wins: an
                            // unconditional define supersedes every
                            // earlier (including conditional) one.
                            raw.insert(ws_name.to_string(), vec![expr.to_string()]);
                            varying.remove(ws_name);
                        } else {
                            let exprs = raw.entry(ws_name.to_string()).or_default();
                            if !exprs.iter().any(|e| e == expr) {
                                exprs.push(expr.to_string());
                            }
                        }
                    }
                }
            }
            activity.note_define(ident_name, seq_expr.as_deref(), definitely_active);
        }
    }
    let mut out: HashMap<String, usize> = HashMap::new();
    let mut dropped: std::collections::HashSet<String> = varying;
    // Iterate to a fixpoint so defines used before their own definition still resolve.
    for _ in 0..raw.len() {
        let mut progress = false;
        for (name, exprs) in &raw {
            if out.contains_key(name) || dropped.contains(name) {
                continue;
            }
            let mut values: Vec<i64> = Vec::new();
            let mut all_resolved = true;
            for expr in exprs {
                match eval_int_expr_usize_map(expr, &out).filter(|v| *v >= 0) {
                    Some(v) => {
                        if !values.contains(&v) {
                            values.push(v);
                        }
                    }
                    None => {
                        all_resolved = false;
                        break;
                    }
                }
            }
            if !all_resolved {
                continue;
            }
            progress = true;
            if values.len() == 1 {
                out.insert(name.clone(), values[0] as usize);
            } else {
                dropped.insert(name.clone());
            }
        }
        if !progress {
            break;
        }
    }
    out
}

/// [`eval_int_expr`] over a non-negative `usize` define map (the
/// collected-int-defines environment): converts once per call.
fn eval_int_expr_usize_map(expr: &str, defines: &HashMap<String, usize>) -> Option<i64> {
    let converted: HashMap<String, i64> = defines
        .iter()
        .map(|(k, &v)| (k.clone(), v as i64))
        .collect();
    eval_int_expr(expr, &converted)
}

/// Evaluates a simple integer constant expression (`16 * 2 + 1`, `(N)`, `-3`) over
/// literals and already-resolved defines. `None` for anything else (calls, floats,
/// unknown identifiers, division by zero).
fn eval_int_expr(expr: &str, defines: &HashMap<String, i64>) -> Option<i64> {
    struct P<'a> {
        bytes: &'a [u8],
        pos: usize,
        defines: &'a HashMap<String, i64>,
        depth: usize,
    }
    impl<'a> P<'a> {
        fn skip_ws(&mut self) {
            while self.pos < self.bytes.len() && (self.bytes[self.pos] as char).is_whitespace() {
                self.pos += 1;
            }
        }
        fn peek(&mut self) -> Option<u8> {
            self.skip_ws();
            self.bytes.get(self.pos).copied()
        }
        fn cast_kind_of(ty: &str) -> Option<&'static str> {
            match ty {
                "int" | "int32_t" | "int32" => Some("i32"),
                "uint" | "uint32_t" | "uint32" => Some("u32"),
                "short" | "int16_t" | "int16" => Some("i16"),
                "ushort" | "uint16_t" | "uint16" => Some("u16"),
                "char" | "int8_t" | "int8" | "s8" => Some("i8"),
                "uchar" | "uint8_t" | "uint8" | "u8" => Some("u8"),
                "long" | "int64_t" | "int64" | "longlong" | "ulong" | "uint64_t" | "uint64" => {
                    Some("i64")
                }
                "float" | "double" => Some("f64"),
                "bool" => Some("bool"),
                _ => None,
            }
        }
        fn apply_cast(kind: &str, v: i64) -> i64 {
            match kind {
                "i32" => v as i32 as i64,
                "u32" => v as u32 as i64,
                "i16" => v as i16 as i64,
                "u16" => v as u16 as i64,
                "i8" => v as i8 as i64,
                "u8" => v as u8 as i64,
                "f64" => v as f64 as i64,
                "bool" => (v != 0) as i64,
                _ => v,
            }
        }
        /// Reads one identifier word (skipping leading whitespace);
        /// `""` when the next non-whitespace byte is not a word byte.
        fn take_word(&mut self) -> &'a str {
            self.skip_ws();
            let start = self.pos;
            while self.pos < self.bytes.len()
                && ((self.bytes[self.pos] as char).is_ascii_alphanumeric()
                    || self.bytes[self.pos] == b'_')
            {
                self.pos += 1;
            }
            std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or("")
        }
        /// Cast kind for a (possibly multi-word) integer type spelling:
        /// `unsigned long long`, `signed char`, `long long`,
        /// `unsigned short`, … — the spaced forms fold exactly like
        /// their single-token spellings (`ulonglong`/`longlong`).
        fn cast_kind_of_words(words: &[&str]) -> Option<&'static str> {
            if words.is_empty() {
                return None;
            }
            // Single-token spellings (`uint`, `ushort`, `int32_t`, …)
            // resolve directly; only bare `unsigned`/`signed` fall
            // through to the multi-word assembly below.
            if words.len() == 1 && !matches!(words[0], "unsigned" | "signed") {
                return Self::cast_kind_of(words[0]);
            }
            let (unsigned, had_sign, rest) = match words[0] {
                "unsigned" => (true, true, &words[1..]),
                "signed" => (false, true, &words[1..]),
                _ => (false, false, words),
            };
            let ty: &str = match rest {
                [] => {
                    if had_sign {
                        if unsigned {
                            "uint"
                        } else {
                            "int"
                        }
                    } else {
                        return None;
                    }
                }
                ["int"] => {
                    if unsigned {
                        "uint"
                    } else {
                        "int"
                    }
                }
                ["long"]
                | ["long", "int"]
                | ["long", "long"]
                | ["long", "long", "int"]
                | ["longlong"] => {
                    if unsigned {
                        "ulong"
                    } else {
                        "long"
                    }
                }
                ["short"] | ["short", "int"] => {
                    if unsigned {
                        "ushort"
                    } else {
                        "short"
                    }
                }
                ["char"] => {
                    if unsigned {
                        "uchar"
                    } else {
                        "char"
                    }
                }
                _ => return None,
            };
            Self::cast_kind_of(ty)
        }
        /// Parenthesized-type cast (`(int)(expr)`, `(unsigned
        /// long)x`): the `(` factor branch would otherwise read the
        /// type name as a parenthesized value. Outer `None` = not a
        /// paren cast (position restored); `Some(None)` = cast commit
        /// but the operand failed to fold.
        fn try_paren_cast(&mut self) -> Option<Option<i64>> {
            let save = self.pos;
            self.pos += 1;
            let w1 = self.take_word();
            if w1.is_empty() {
                self.pos = save;
                return None;
            }
            // Multi-word spellings (`unsigned long long`, `signed
            // char`, `long long`): greedily collect following cast
            // words; anything else ends the type (the `)` check below
            // then decides cast vs. parenthesized value).
            let mut words: Vec<&'a str> = vec![w1];
            loop {
                if words.len() >= 4 {
                    break;
                }
                let save_word = self.pos;
                let w = self.take_word();
                if matches!(w, "int" | "long" | "short" | "char") {
                    words.push(w);
                } else {
                    self.pos = save_word;
                    break;
                }
            }
            let Some(kind) = Self::cast_kind_of_words(&words) else {
                self.pos = save;
                return None;
            };
            if self.peek() != Some(b')') {
                self.pos = save;
                return None;
            }
            self.pos += 1;
            if self.depth >= MAX_EXPR_RECURSION_DEPTH {
                return Some(None);
            }
            self.depth += 1;
            let v = self.factor();
            self.depth -= 1;
            Some(v.map(|x| Self::apply_cast(kind, x)))
        }
        fn expr(&mut self) -> Option<i64> {
            // C/GLSL precedence, loosest first: `|` ^ `&` `<<`/`>>`
            // additive multiplicative. Bitwise/shift operands are
            // constant expressions in defines and bracket dimensions
            // alike, so they evaluate here instead of failing closed
            // (bracket_dim_count and the define re-emit fold through
            // this parser).
            let mut lhs = self.xor_expr()?;
            loop {
                if self.peek() == Some(b'|') {
                    self.pos += 1;
                    lhs |= self.xor_expr()?;
                } else {
                    return Some(lhs);
                }
            }
        }
        fn xor_expr(&mut self) -> Option<i64> {
            let mut lhs = self.and_expr()?;
            loop {
                if self.peek() == Some(b'^') {
                    self.pos += 1;
                    lhs ^= self.and_expr()?;
                } else {
                    return Some(lhs);
                }
            }
        }
        fn and_expr(&mut self) -> Option<i64> {
            let mut lhs = self.shift_expr()?;
            loop {
                if self.peek() == Some(b'&') {
                    self.pos += 1;
                    lhs &= self.shift_expr()?;
                } else {
                    return Some(lhs);
                }
            }
        }
        fn shift_expr(&mut self) -> Option<i64> {
            let mut lhs = self.additive()?;
            loop {
                match self.peek() {
                    Some(b'<') if self.bytes.get(self.pos + 1) == Some(&b'<') => {
                        self.pos += 2;
                        let rhs = self.additive()?;
                        lhs = lhs.checked_shl(u32::try_from(rhs).ok()?)?;
                    }
                    Some(b'>') if self.bytes.get(self.pos + 1) == Some(&b'>') => {
                        self.pos += 2;
                        let rhs = self.additive()?;
                        lhs = lhs.checked_shr(u32::try_from(rhs).ok()?)?;
                    }
                    _ => return Some(lhs),
                }
            }
        }
        fn additive(&mut self) -> Option<i64> {
            let mut lhs = self.term()?;
            loop {
                match self.peek() {
                    Some(b'+') => {
                        self.pos += 1;
                        lhs = lhs.checked_add(self.term()?)?;
                    }
                    Some(b'-') => {
                        self.pos += 1;
                        lhs = lhs.checked_sub(self.term()?)?;
                    }
                    _ => return Some(lhs),
                }
            }
        }
        fn term(&mut self) -> Option<i64> {
            let mut lhs = self.factor()?;
            loop {
                match self.peek() {
                    Some(b'*') => {
                        self.pos += 1;
                        lhs = lhs.checked_mul(self.factor()?)?;
                    }
                    Some(b'/') => {
                        self.pos += 1;
                        let rhs = self.factor()?;
                        if rhs == 0 {
                            return None;
                        }
                        // Checked: `i64::MIN / -1` overflows (and a
                        // crafted define evaluating `MIN / -1` used
                        // to panic instead of failing closed).
                        lhs = lhs.checked_div(rhs)?;
                    }
                    Some(b'%') => {
                        self.pos += 1;
                        let rhs = self.factor()?;
                        if rhs == 0 {
                            return None;
                        }
                        lhs = lhs.checked_rem(rhs)?;
                    }
                    _ => return Some(lhs),
                }
            }
        }
        fn factor(&mut self) -> Option<i64> {
            match self.peek()? {
                b'(' => {
                    // Parenthesized-type cast (`(int)(expr)`).
                    if let Some(cast) = self.try_paren_cast() {
                        return cast;
                    }
                    // Depth cap: `((((…` / `-----…` in a define or array
                    // length must fail closed, not overflow the stack.
                    if self.depth >= MAX_EXPR_RECURSION_DEPTH {
                        return None;
                    }
                    self.pos += 1;
                    self.depth += 1;
                    let v = self.expr();
                    self.depth -= 1;
                    let v = v?;
                    if self.peek()? != b')' {
                        return None;
                    }
                    self.pos += 1;
                    Some(v)
                }
                b'-' => {
                    if self.depth >= MAX_EXPR_RECURSION_DEPTH {
                        return None;
                    }
                    self.pos += 1;
                    self.depth += 1;
                    let v = self.factor();
                    self.depth -= 1;
                    v?.checked_neg()
                }
                b'+' => {
                    if self.depth >= MAX_EXPR_RECURSION_DEPTH {
                        return None;
                    }
                    self.pos += 1;
                    self.depth += 1;
                    let v = self.factor();
                    self.depth -= 1;
                    v
                }
                b'~' => {
                    if self.depth >= MAX_EXPR_RECURSION_DEPTH {
                        return None;
                    }
                    self.pos += 1;
                    self.depth += 1;
                    let v = self.factor();
                    self.depth -= 1;
                    v.map(|x| !x)
                }
                b'!' => {
                    if self.depth >= MAX_EXPR_RECURSION_DEPTH {
                        return None;
                    }
                    self.pos += 1;
                    self.depth += 1;
                    let v = self.factor();
                    self.depth -= 1;
                    v.map(|x| (x == 0) as i64)
                }
                b'0'..=b'9' => {
                    let start = self.pos;
                    // Binary literals (`0b101`) are integer constants too.
                    if self.bytes[self.pos..].starts_with(b"0b")
                        || self.bytes[self.pos..].starts_with(b"0B")
                    {
                        self.pos += 2;
                        while self.pos < self.bytes.len()
                            && matches!(self.bytes[self.pos], b'0' | b'1')
                        {
                            self.pos += 1;
                        }
                        let digits_end = self.pos;
                        while self.pos < self.bytes.len()
                            && matches!(self.bytes[self.pos], b'u' | b'U' | b'l' | b'L')
                        {
                            self.pos += 1;
                        }
                        let s = std::str::from_utf8(&self.bytes[start + 2..digits_end]).ok()?;
                        return i64::from_str_radix(s, 2).ok();
                    }
                    // Hex literals (`0x10`) are integer constants too.
                    if self.bytes[self.pos..].starts_with(b"0x")
                        || self.bytes[self.pos..].starts_with(b"0X")
                    {
                        self.pos += 2;
                        while self.pos < self.bytes.len()
                            && (self.bytes[self.pos] as char).is_ascii_hexdigit()
                        {
                            self.pos += 1;
                        }
                        let digits_end = self.pos;
                        // Integer literal suffixes (`0x10u`, `0x10ul`): consume the
                        // `u`/`l` run so the value parses instead of failing the
                        // end-of-expression check on the leftover suffix.
                        while self.pos < self.bytes.len()
                            && matches!(self.bytes[self.pos], b'u' | b'U' | b'l' | b'L')
                        {
                            self.pos += 1;
                        }
                        let s = std::str::from_utf8(&self.bytes[start + 2..digits_end]).ok()?;
                        return i64::from_str_radix(s, 16).ok();
                    }
                    while self.pos < self.bytes.len()
                        && (self.bytes[self.pos] as char).is_ascii_digit()
                    {
                        self.pos += 1;
                    }
                    let digits_end = self.pos;
                    while self.pos < self.bytes.len()
                        && matches!(self.bytes[self.pos], b'u' | b'U' | b'l' | b'L')
                    {
                        self.pos += 1;
                    }
                    // Leading-zero literals are octal in GLSL/HLSL
                    // (`010` is 8, not 10): parse base 8 whenever the
                    // digit run has more than one digit and leads with 0
                    // (a stray 8/9 digit then fails closed as invalid).
                    let digits = std::str::from_utf8(&self.bytes[start..digits_end]).ok()?;
                    if digits.len() > 1 && digits.starts_with('0') {
                        i64::from_str_radix(digits, 8).ok()
                    } else {
                        digits.parse::<i64>().ok()
                    }
                }
                b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                    let start = self.pos;
                    while self.pos < self.bytes.len()
                        && ((self.bytes[self.pos] as char).is_ascii_alphanumeric()
                            || self.bytes[self.pos] == b'_')
                    {
                        self.pos += 1;
                    }
                    let name = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                    // Integer casts (`(int)expr`, `(uint)(expr)`,
                    // `(unsigned long)expr`, `unsigned long long(x)`,
                    // `signed char(x)`, `long long(x)`, …) fold through
                    // the cast: defined widths truncate/wrap like the
                    // typed conversion, so `[ (int)(1 << 4) ]` dimensions
                    // and shift-built defines resolve instead of failing.
                    // Collect following cast words (the spaced
                    // multi-word spellings); the position is restored
                    // to just after the first word when no functional
                    // cast follows, so a define lookup / operator parse
                    // still sees the remaining words.
                    let after_first = self.pos;
                    let mut words: Vec<&'a str> = vec![name];
                    loop {
                        if words.len() >= 4 {
                            break;
                        }
                        let save_word = self.pos;
                        let w = self.take_word();
                        if matches!(w, "int" | "long" | "short" | "char") {
                            words.push(w);
                        } else {
                            self.pos = save_word;
                            break;
                        }
                    }
                    let cast = Self::cast_kind_of_words(&words);
                    if let Some(kind) = cast {
                        if self.peek() == Some(b'(') {
                            if self.depth >= MAX_EXPR_RECURSION_DEPTH {
                                return None;
                            }
                            self.pos += 1;
                            self.depth += 1;
                            // Functional cast (`uint(expr)`): the
                            // argument is a full expression.
                            let v = self.expr();
                            self.depth -= 1;
                            let v = v?;
                            if self.peek()? != b')' {
                                return None;
                            }
                            self.pos += 1;
                            return Some(Self::apply_cast(kind, v));
                        }
                        // Not a functional cast: un-consume the extra
                        // cast words so the parse below sees them.
                        self.pos = after_first;
                    } else {
                        self.pos = after_first;
                    }
                    // A following `(` is a call, not a define value.
                    if self.peek() == Some(b'(') {
                        return None;
                    }
                    self.defines.get(name).copied()
                }
                _ => None,
            }
        }
    }
    let mut p = P {
        bytes: expr.as_bytes(),
        pos: 0,
        defines,
        depth: 0,
    };
    let v = p.expr()?;
    p.skip_ws();
    (p.pos == p.bytes.len()).then_some(v)
}

/// Source lines with wrapped `uniform` declarations joined onto one
/// logical line (`uniform vec4 g_A,\n g_B;` → one line): a uniform
/// declaration starter with no terminating `;` accumulates its
/// continuation lines (comments stripped per line) until the `;`.
/// Line-based uniform collection otherwise dropped every declarator
/// after the first line, and the 450 rewrite leaked the continuation
/// into the body as a bare `g_B;`.
pub(crate) fn joined_uniform_lines(src: &str) -> Vec<String> {
    // Whole-source mask first (block-comment state carried across
    // lines): every scan here is code-only, and per-line stripping
    // treated continuation lines of a multi-line `/* … */` as code
    // (phantom starters/declarators) while missing block-comment-led
    // starters on the first line. Masked lines stay aligned 1:1 with
    // the physical lines.
    let masked_src = strip_comments(src);
    let lines: Vec<&str> = masked_src.lines().collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let first = lines[i].trim();
        // Mid-line starters count too (`float g = 1.0; uniform vec4
        // g_A,`): the segment after the last `;` is the starter, and
        // joining runs until that segment terminates.
        if unterminated_uniform_start(first) {
            let mut j = i + 1;
            // Directive break+resume with conditional collection: a
            // `#…` line never folds into the declarator list. A
            // non-conditional directive at depth 0 (or an `#endif`
            // closing a conditional opened before this declaration)
            // defers and joining resumes on the SAME logical line. A
            // conditional directive instead breaks the current segment
            // as its own logical line, and declarators inside each
            // branch (and after the `#endif`) resume with the type
            // prefix as separate logical lines — the old break-and-drop
            // lost every conditional/post-`#endif` declarator from the
            // collection scans. A segment that terminates inside a
            // branch ends that branch's collection (following branch
            // lines pass through verbatim until the next branch
            // directive resumes collection for the alternative).
            let mut segments: Vec<String> = Vec::new();
            let mut deferred: Vec<String> = Vec::new();
            let mut cur: Option<String> = Some(first.to_string());
            let mut resume_prefix: Option<String> = None;
            let mut cond_depth = 0i32;
            // `cur.is_none()` awaiting mode: resume-with-prefix at the
            // next non-directive line (true) vs pass branch lines
            // through verbatim until a branch directive (false).
            let mut await_resume = true;
            loop {
                if let Some(c) = &cur {
                    if !unterminated_uniform_start(&strip_comments(c)) {
                        if cond_depth == 0 {
                            break;
                        }
                        segments.push(cur.take().unwrap());
                        await_resume = false;
                        continue;
                    }
                }
                if j >= lines.len() {
                    break;
                }
                let cont_masked = lines[j].trim();
                if cont_masked.starts_with('#') {
                    let kw = directive_keyword(cont_masked);
                    let depth_before = cond_depth;
                    let segment_break = depth_before > 0
                        || matches!(kw, Some("if" | "ifdef" | "ifndef" | "elif" | "else"));
                    if cur.is_some() && segment_break {
                        let emitted = cur.take().unwrap();
                        if resume_prefix.is_none() {
                            let full =
                                resumed_decl_prefix(&emitted).unwrap_or_else(|| emitted.clone());
                            let seg_start = full.rfind([';', '}']).map_or(0, |at| at + 1);
                            resume_prefix = Some(full[seg_start..].to_string());
                        }
                        segments.push(emitted);
                        segments.push(lines[j].to_string());
                        await_resume = true;
                    } else if cur.is_some() {
                        deferred.push(lines[j].to_string());
                    } else {
                        segments.push(lines[j].to_string());
                    }
                    match kw {
                        Some("if" | "ifdef" | "ifndef") => cond_depth += 1,
                        Some("endif") => {
                            if cond_depth > 0 {
                                cond_depth -= 1;
                            }
                        }
                        _ => {}
                    }
                    if cur.is_none()
                        && (matches!(kw, Some("elif" | "else"))
                            || (kw == Some("endif") && cond_depth == 0))
                    {
                        await_resume = true;
                    }
                    j += 1;
                    continue;
                }
                match &mut cur {
                    Some(c) => {
                        c.push(' ');
                        c.push_str(cont_masked);
                    }
                    None => {
                        if await_resume {
                            let prefix = resume_prefix.clone().unwrap_or_default();
                            cur = Some(format!("{prefix}{cont_masked}"));
                        } else {
                            segments.push(lines[j].to_string());
                        }
                    }
                }
                j += 1;
            }
            if let Some(c) = cur {
                segments.push(c);
            }
            out.extend(segments);
            out.extend(deferred);
            i = j;
        } else {
            out.push(lines[i].to_string());
            i += 1;
        }
    }
    out
}

/// Prefix of a (masked) wrapped declaration through its type token
/// (`uniform vec4`, `flat varying vec3`, `float g; uniform mat4` →
/// the same text up to and including the type): the resume prefix
/// for declarators continuing after an intervening `#directive` in
/// the GLSL 450 rewrite, where the pre-directive declarators were
/// already emitted and must not be emitted again.
fn resumed_decl_prefix(masked_acc: &str) -> Option<String> {
    fn skip_decl_quals<'a>(mut rest: &'a str) -> &'a str {
        loop {
            let after_layout = skip_layout_prefix(rest);
            if after_layout.len() < rest.trim_start().len() {
                rest = after_layout;
                continue;
            }
            let t = rest.trim_start();
            let first = t.split_whitespace().next().unwrap_or("");
            if matches!(
                first,
                "highp"
                    | "mediump"
                    | "lowp"
                    | "flat"
                    | "smooth"
                    | "centroid"
                    | "noperspective"
                    | "sample"
                    | "invariant"
                    | "const"
                    | "static"
            ) && t.len() > first.len()
            {
                rest = t[first.len()..].trim_start();
                continue;
            }
            return t;
        }
    }
    // The qualifier-only early returns must end with a separating space
    // like the normal return below: callers splice the prefix directly
    // onto the resumed line (`format!("{prefix}{line}")`), so a bare
    // `uniform`/`flat` prefix glued the first declarator onto the keyword.
    fn with_trailing_space(s: &str) -> String {
        let mut out = s.to_string();
        if !out.is_empty() && !out.ends_with(char::is_whitespace) {
            out.push(' ');
        }
        out
    }
    let seg_start = masked_acc.rfind([';', '}']).map(|i| i + 1).unwrap_or(0);
    let seg = &masked_acc[seg_start..];
    let rest = skip_decl_quals(seg);
    if rest.is_empty() {
        return Some(with_trailing_space(masked_acc));
    }
    let kw_end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let after_kw = skip_decl_quals(&rest[kw_end..]);
    if after_kw.is_empty() {
        return Some(with_trailing_space(masked_acc));
    }
    let ty_end_rel = after_kw.find(char::is_whitespace).unwrap_or(after_kw.len());
    let ty_end_in_seg =
        (after_kw.as_ptr() as usize).saturating_sub(seg.as_ptr() as usize) + ty_end_rel;
    let mut prefix = masked_acc[..seg_start + ty_end_in_seg].to_string();
    prefix.push(' ');
    Some(prefix)
}

/// [`joined_uniform_lines`] variant that preserves trailing `//`
/// comments: a wrapped declaration's metadata lives in the comment on
/// the first (or a continuation) line, and joining must carry it onto
/// the logical line so every declarator maps its defaults.
fn joined_uniform_lines_with_comments(src: &str) -> Vec<String> {
    // Whole-source block-comment mask (`//` comments preserved, string
    // aware): code and metadata inside a (multi-line) `/* … */` never
    // join or annotate, while trailing `//` metadata still carries onto
    // the joined line. Lines stay aligned 1:1 with the physical lines.
    let masked_src = mask_block_comments(src);
    let lines: Vec<&str> = masked_src.lines().collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let first = lines[i].trim();
        let (first_code, first_comment) = match first.split_once("//") {
            Some((code, comment)) => (code.trim(), Some(comment.trim())),
            None => (first, None),
        };
        if unterminated_uniform_start(&strip_comments(first_code)) {
            let mut comments: Vec<&str> = Vec::new();
            if let Some(c) = first_comment {
                if !c.is_empty() {
                    comments.push(c);
                }
            }
            let mut j = i + 1;
            // Directive break+resume with conditional collection, like
            // `joined_uniform_lines`: non-conditional directives at
            // depth 0 defer and joining resumes on the same logical
            // line; conditional directives break segments, and branch
            // / post-`#endif` declarators resume with the type prefix
            // as separate logical lines. Every `//` comment gathered
            // across the block is carried onto each declaration segment
            // (the metadata mapping needs it on the segment holding
            // its declarators).
            let mut segments: Vec<(String, bool)> = Vec::new();
            let mut deferred: Vec<String> = Vec::new();
            let mut cur: Option<String> = Some(first_code.to_string());
            let mut resume_prefix: Option<String> = None;
            let mut cond_depth = 0i32;
            let mut await_resume = true;
            loop {
                if let Some(c) = &cur {
                    if !unterminated_uniform_start(&strip_comments(c)) {
                        if cond_depth == 0 {
                            break;
                        }
                        segments.push((cur.take().unwrap(), true));
                        await_resume = false;
                        continue;
                    }
                }
                if j >= lines.len() {
                    break;
                }
                let cont_masked = lines[j].trim();
                if cont_masked.starts_with('#') {
                    let kw = directive_keyword(cont_masked);
                    let depth_before = cond_depth;
                    let segment_break = depth_before > 0
                        || matches!(kw, Some("if" | "ifdef" | "ifndef" | "elif" | "else"));
                    if cur.is_some() && segment_break {
                        let emitted = cur.take().unwrap();
                        if resume_prefix.is_none() {
                            let full =
                                resumed_decl_prefix(&emitted).unwrap_or_else(|| emitted.clone());
                            let seg_start = full.rfind([';', '}']).map_or(0, |at| at + 1);
                            resume_prefix = Some(full[seg_start..].to_string());
                        }
                        segments.push((emitted, true));
                        segments.push((lines[j].to_string(), false));
                        await_resume = true;
                    } else if cur.is_some() {
                        deferred.push(lines[j].to_string());
                    } else {
                        segments.push((lines[j].to_string(), false));
                    }
                    match kw {
                        Some("if" | "ifdef" | "ifndef") => cond_depth += 1,
                        Some("endif") => {
                            if cond_depth > 0 {
                                cond_depth -= 1;
                            }
                        }
                        _ => {}
                    }
                    if cur.is_none()
                        && (matches!(kw, Some("elif" | "else"))
                            || (kw == Some("endif") && cond_depth == 0))
                    {
                        await_resume = true;
                    }
                    j += 1;
                    continue;
                }
                let (cont_code, cont_comment) = match cont_masked.split_once("//") {
                    Some((code, comment)) => (code.trim(), Some(comment.trim())),
                    None => (cont_masked, None),
                };
                match &mut cur {
                    Some(c) => {
                        c.push(' ');
                        c.push_str(cont_code);
                        if let Some(cm) = cont_comment {
                            if !cm.is_empty() {
                                comments.push(cm);
                            }
                        }
                    }
                    None => {
                        if await_resume {
                            let prefix = resume_prefix.clone().unwrap_or_default();
                            cur = Some(format!("{prefix}{cont_code}"));
                            if let Some(cm) = cont_comment {
                                if !cm.is_empty() {
                                    comments.push(cm);
                                }
                            }
                        } else {
                            segments.push((lines[j].to_string(), false));
                        }
                    }
                }
                j += 1;
            }
            if let Some(c) = cur {
                segments.push((c, true));
            }
            for (segment, is_decl) in segments {
                if is_decl && !comments.is_empty() {
                    out.push(format!("{segment} // {}", comments.join(" ")));
                } else {
                    out.push(segment);
                }
            }
            out.extend(deferred);
            i = j;
        } else {
            out.push(lines[i].to_string());
            i += 1;
        }
    }
    out
}

/// Text after a global `const int` head (`static const int …`,
/// `const static int …`, `const int …`, precision qualifiers interspersed
/// in any position): `static` may precede or follow `const`, so both
/// spellings collect (and both strip twins recognise the declaration).
/// Returns the declarator text after `int`, or `None` when the head is
/// not a const-int declaration.
fn const_int_decl_rest(s: &str) -> Option<&str> {
    let mut rest = s.trim_start();
    let mut saw_const = false;
    loop {
        rest = strip_precision_qualifiers(rest);
        let word_end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        let word = &rest[..word_end];
        if word == "const" {
            saw_const = true;
        } else if word != "static" {
            break;
        }
        if word_end >= rest.len() || !rest[word_end..].starts_with(char::is_whitespace) {
            return None;
        }
        rest = rest[word_end..].trim_start();
    }
    if !saw_const {
        return None;
    }
    strip_precision_qualifiers(rest)
        .strip_prefix("int")
        .filter(|after| after.starts_with(char::is_whitespace))
}

/// Strips leading precision qualifiers (`highp`/`mediump`/`lowp` run).
fn strip_precision_qualifiers(mut s: &str) -> &str {
    loop {
        let word = s.split_whitespace().next().unwrap_or("");
        if matches!(word, "highp" | "mediump" | "lowp") && s.len() > word.len() {
            s = s[word.len()..].trim_start();
        } else {
            return s;
        }
    }
}

/// Global `const int` definitions (`const int N = 4;`, grouped
/// declarators included), folded through the collected `#define`s and
/// each other. Only depth-0 declarations count: a function-local shadow
/// is not an array-length definition for the block emitted before the
/// body.
///
/// Every declaration of a name is kept (not just the first): a name
/// declared with two different folded values in one stage can only be
/// legal under mutually exclusive preprocessor branches
/// (`#ifdef BIG const int N = 8; #else const int N = 4; #endif`), so such
/// names are reported in the second return (branch-varying) and left
/// out of the value map — there is no single stage value to re-emit
/// ahead of the UBO, and picking the first branch's value silently
/// rewrote the inactive branch. Callers collect per stage: the same
/// name may have one clean value in the vertex stage and be
/// branch-varying (or differently valued) in the fragment stage.
fn collect_global_const_ints(
    sources: &[&str],
    int_defines: &HashMap<String, usize>,
) -> (HashMap<String, i64>, std::collections::HashSet<String>) {
    let mut raw: HashMap<String, Vec<String>> = HashMap::new();
    for src in sources {
        // Join wrapped `const` declarations first (shared
        // `wrapped_decl_starter` rule): a continuation declarator of a
        // grouped/wrapped `const int` (`const int A = 1,\n B = 2;`)
        // was never collected per-physical-line, so the UBO emitted
        // ahead of the body sized/declared without it.
        let physical: Vec<&str> = src.lines().collect();
        // Whole-source masked twin (aligned 1:1) for directive detection
        // while joining: a `#…` inside a block comment is not a break.
        let masked_physical_src = strip_comments(src);
        let masked_physical: Vec<&str> = masked_physical_src.lines().collect();
        // Block-comment start state per physical line: the `//` splits
        // below must be real-comment aware (a `//` inside a carried
        // `/* … */` span is block text, not a line comment).
        let physical_in_block = line_block_comment_starts(src);
        let mut logical: Vec<String> = Vec::with_capacity(physical.len());
        let mut li = 0usize;
        // Directive-break resume (like the uniform/attribute joins): a
        // wrapped `const int` interrupted by a `#…` line stops joining
        // at the directive instead of folding it into the declarator
        // list, and the first line after the directive (or after the
        // `#endif` closing an intervening conditional) resumes with
        // the type-only prefix prepended.
        let mut resume_prefix: Option<String> = None;
        let mut resume_armed = false;
        let mut resume_cond_depth = 0i32;
        // Open resumed segment (see the 450 rewrite): branch directives
        // arm the saved prefix for every branch segment.
        let mut resume_segment_open = false;
        while li < physical.len() {
            let masked_line_i = masked_physical.get(li).copied().unwrap_or(physical[li]);
            if masked_line_i.trim().starts_with('#') {
                if resume_prefix.is_some() {
                    // Branch-arming resume (mirrors the 450 rewrite).
                    match directive_keyword(masked_line_i.trim()) {
                        Some("if" | "ifdef" | "ifndef") => {
                            resume_cond_depth += 1;
                            if resume_segment_open {
                                resume_armed = true;
                            }
                            resume_segment_open = false;
                        }
                        Some("elif" | "else") => {
                            resume_armed = true;
                            resume_segment_open = false;
                        }
                        Some("endif") => {
                            if resume_cond_depth > 0 {
                                resume_cond_depth -= 1;
                            }
                            if resume_segment_open || resume_cond_depth == 0 {
                                resume_armed = true;
                            }
                            resume_segment_open = false;
                        }
                        _ => {
                            if resume_segment_open || resume_cond_depth == 0 {
                                resume_armed = true;
                            }
                        }
                    }
                }
                logical.push(physical[li].to_string());
                li += 1;
                continue;
            }
            let mut resume_applied = false;
            let code_i_owned: String = if resume_prefix.is_some() && resume_armed {
                let prefix = resume_prefix.clone().unwrap();
                resume_applied = true;
                resume_segment_open = true;
                resume_armed = false;
                format!(
                    "{prefix}{}",
                    split_real_line_comment(
                        physical[li],
                        physical_in_block.get(li).copied().unwrap_or(false)
                    )
                    .0
                )
            } else {
                split_real_line_comment(
                    physical[li],
                    physical_in_block.get(li).copied().unwrap_or(false),
                )
                .0
                .to_string()
            };
            let code_i = code_i_owned.as_str();
            // Masked starter segment: a block-comment-led wrapped `const`
            // (`/*c*/ const int A = 1,`) read `/*c*/` as the first token
            // under the `//`-only strip and never joined.
            let masked_i = strip_comments(code_i);
            let seg = masked_i
                .rsplit([';', '}'])
                .next()
                .unwrap_or(&masked_i)
                .trim();
            if wrapped_decl_starter(seg, &["const"]) {
                let mut acc = code_i.to_string();
                let mut j = li + 1;
                while j < physical.len() {
                    // Directive break (masked detection): never fold a
                    // `#…` line into the declarator list — stop here
                    // and let the outer loop's resume arm the prefix
                    // for the first line after the directive.
                    let cont_masked = masked_physical.get(j).copied().unwrap_or(physical[j]);
                    if cont_masked.trim().starts_with('#') {
                        // Resume prefix through the `int` token:
                        // `resumed_decl_prefix` is shaped for storage
                        // heads (`uniform vec4 …`) and would read the
                        // first declarator as the type after `const`.
                        let masked_acc = strip_comments(&acc);
                        let seg_start = masked_acc.rfind([';', '}']).map_or(0, |at| at + 1);
                        let raw_tail = &masked_acc[seg_start..];
                        let lead = raw_tail.len() - raw_tail.trim_start().len();
                        let tail = raw_tail.trim_start();
                        resume_prefix = Some(match const_int_decl_rest(tail) {
                            Some(rest) => {
                                let mut p = masked_acc
                                    [seg_start..seg_start + lead + (tail.len() - rest.len())]
                                    .to_string();
                                p.push(' ');
                                p
                            }
                            None => {
                                let full = resumed_decl_prefix(&masked_acc)
                                    .unwrap_or_else(|| masked_acc.clone());
                                let s = full.rfind([';', '}']).map_or(0, |at| at + 1);
                                full[s..].to_string()
                            }
                        });
                        resume_armed = false;
                        resume_segment_open = true;
                        resume_cond_depth = 0;
                        break;
                    }
                    let cont_code = split_real_line_comment(
                        physical[j],
                        physical_in_block.get(j).copied().unwrap_or(false),
                    )
                    .0;
                    let terminated = strip_comments(cont_code).contains(';');
                    acc.push(' ');
                    acc.push_str(cont_code.trim());
                    j += 1;
                    if terminated {
                        break;
                    }
                }
                // Terminated resumed segment closes (mirrors the 450
                // rewrite); inside a branch the prefix is kept.
                if resume_applied && strip_comments(&acc).contains(';') {
                    resume_segment_open = false;
                    resume_armed = false;
                    if resume_cond_depth == 0 {
                        resume_prefix = None;
                    }
                }
                logical.push(acc);
                li = j;
            } else {
                if resume_applied && strip_comments(code_i).contains(';') {
                    resume_segment_open = false;
                    resume_armed = false;
                    if resume_cond_depth == 0 {
                        resume_prefix = None;
                    }
                }
                // `code_i` (not the raw physical line): a resumed line
                // carries its type prefix there, and the segment scan
                // below strips `//` comments from logical lines anyway.
                logical.push(code_i.to_string());
                li += 1;
            }
        }
        // Comment-masked twin of the logical lines (block comments masked
        // across lines via the whole-source strip): brace depth below is
        // counted on the mask, so a `{`/`}` inside a `/* … */` spanning
        // lines never moves the depth. `strip_comments` preserves byte
        // length, so segment offsets in `code` index the mask directly.
        let masked_logical = strip_comments(&logical.join("\n"));
        let masked_lines: Vec<&str> = masked_logical.split('\n').collect();
        let logical_in_block = line_block_comment_starts(&logical.join("\n"));
        // Provable-condition activity (see `CondActivity`): a global
        // const under a provably-dead branch (`#if 0`, a definite
        // `#undef`'d `#ifdef`, …) is not a declaration of this stage
        // and must not drag its name into the branch-varying set
        // beside the live branch's value.
        let mut activity = CondActivity::new();
        let mut depth = 0i32;
        for (line_idx, line) in logical.iter().enumerate() {
            let code = split_real_line_comment(
                line,
                logical_in_block.get(line_idx).copied().unwrap_or(false),
            )
            .0;
            let masked_code = masked_lines
                .get(line_idx)
                .copied()
                .unwrap_or("")
                .get(..code.len())
                .unwrap_or("");
            // Segment on `}` boundaries too (treat `}` as a segment
            // terminator like `;`): a global const after a same-line
            // closing brace (`void f(){} const int N = 4;`) sat in a
            // segment a `;`-only split never isolated. Depth is
            // tracked per segment so that const counts as global
            // (depth 0 after the `}`), while a function-local shadow
            // (depth > 0 at its segment start) still does not.
            // Directive activity on the comment-masked line:
            // conditional directives drive the frames, and
            // define/undef lines update the sequential macro state
            // (only when possibly active — a dead branch's defines
            // never reach the stage).
            {
                let masked_line = masked_lines.get(line_idx).copied().unwrap_or("").trim();
                if let Some(kw) = directive_keyword(masked_line) {
                    match kw {
                        "if" | "ifdef" | "ifndef" | "elif" | "else" | "endif" => {
                            let arg = directive_rest(masked_line, kw).unwrap_or("");
                            activity.begin_conditional(kw, arg);
                        }
                        "define" if activity.possibly_active() => {
                            let rest = directive_rest(masked_line, "define")
                                .unwrap_or("")
                                .trim_start();
                            let ident_end = rest
                                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                                .unwrap_or(rest.len());
                            let ident_name = &rest[..ident_end];
                            if !ident_name.is_empty()
                                && ident_name
                                    .chars()
                                    .next()
                                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                            {
                                let function_like =
                                    rest.as_bytes().get(ident_name.len()) == Some(&b'(');
                                let expr = if function_like {
                                    None
                                } else {
                                    Some(rest[ident_name.len()..].trim())
                                };
                                activity.note_define(
                                    ident_name,
                                    expr,
                                    activity.definitely_active(),
                                );
                            }
                        }
                        "undef" if activity.possibly_active() => {
                            let name = directive_rest(masked_line, "undef")
                                .unwrap_or("")
                                .trim()
                                .split_whitespace()
                                .next()
                                .unwrap_or("");
                            if is_valid_define_name(name) {
                                activity.note_undef(name, activity.definitely_active());
                            }
                        }
                        _ => {}
                    }
                }
            }
            let mut seg_depth = depth;
            // Segment boundaries from the MASKED line, not the raw
            // code: a `;`/`}` inside a block comment (blanked in the
            // mask) must not split the segment — the raw split cut a
            // commented declaration at its comment-internal `;` and
            // read the tail as a fresh segment head.
            for masked_segment in masked_code.split_inclusive([';', '}']) {
                // Advance depth for this segment up front: the
                // `continue`s in the const-acceptance path below must
                // not skip the update (a skipped `{` would read the
                // following function-local segment as global). Braces
                // are counted on the comment-masked segment, never the
                // raw text.
                let seg_depth_before = seg_depth;
                seg_depth += masked_segment.matches('{').count() as i32
                    - masked_segment.matches('}').count() as i32;
                if seg_depth_before == 0 && activity.possibly_active() {
                    // Head-parse the comment-MASKED segment: a leading
                    // block comment (`/* note */ const int N = 4;`)
                    // read as the decl head on the raw text and the
                    // declaration was missed entirely.
                    let seg_text = masked_segment.trim().trim_end_matches([';', '}']).trim();
                    // `(precision|static)* const (precision|static)* int
                    // <declarators>` — `static` before or after `const`.
                    let Some(rest) = const_int_decl_rest(seg_text)
                        .map(|rest| rest.trim())
                        .filter(|rest| !rest.is_empty())
                    else {
                        continue;
                    };
                    for declarator in split_top_level_commas(rest) {
                        let declarator = declarator.trim();
                        let Some(eq) = declarator.char_indices().find_map(|(idx, ch)| {
                            (ch == '=' && declarator[idx + 1..].chars().next() != Some('='))
                                .then_some(idx)
                        }) else {
                            continue;
                        };
                        let name = declarator[..eq].trim();
                        if !name.is_empty()
                            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        {
                            let expr = declarator[eq + 1..].trim().to_string();
                            let exprs = raw.entry(name.to_string()).or_default();
                            if !exprs.contains(&expr) {
                                exprs.push(expr);
                            }
                        }
                    }
                }
            }
            depth = seg_depth;
        }
    }
    // Fixpoint-fold through defines and previously resolved consts. A
    // name resolves only once *every* expression declared for it folds
    // (to one distinct non-negative value); differing folded values
    // mark it branch-varying and it never enters the environment, so
    // other consts cannot silently fold through a branch-chosen value.
    let mut env: HashMap<String, i64> = int_defines
        .iter()
        .map(|(k, &v)| (k.clone(), v as i64))
        .collect();
    let mut out: HashMap<String, i64> = HashMap::new();
    let mut varying: std::collections::HashSet<String> = std::collections::HashSet::new();
    for _ in 0..raw.len() {
        let mut progress = false;
        for (name, exprs) in &raw {
            if out.contains_key(name) || varying.contains(name) {
                continue;
            }
            let mut values: Vec<i64> = Vec::new();
            let mut all_resolved = true;
            for expr in exprs {
                match eval_int_expr(expr, &env).filter(|v| *v >= 0) {
                    Some(v) => {
                        if !values.contains(&v) {
                            values.push(v);
                        }
                    }
                    None => {
                        all_resolved = false;
                        break;
                    }
                }
            }
            if !all_resolved {
                continue;
            }
            progress = true;
            if values.len() == 1 {
                let v = values[0];
                out.insert(name.clone(), v);
                env.insert(name.clone(), v);
            } else {
                varying.insert(name.clone());
            }
        }
        if !progress {
            break;
        }
    }
    (out, varying)
}

/// Recursive-descent evaluator for `#if` conditions: literals,
/// names, `defined(...)`/`defined NAME`, unary `!`/`-`/`+`/`~`,
/// arithmetic/bitwise/shift, comparisons (`==`,`!=`,`<`,`>`,`<=`,`>=`)
/// and compounds (`&&`,`||`) with C precedence. Three-valued: an
/// undecidable operand yields `None` (the caller treats the branch
/// as active), except the logical short-circuits (`0 && x` is false,
/// `1 || x` is true regardless of `x`).
struct PreprocCondParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    defined: &'a HashSet<String>,
    int_defines: &'a HashMap<String, i64>,
    known_undefined: &'a HashSet<String>,
    depth: usize,
}

impl<'a> PreprocCondParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }
    fn eat(&mut self, tok: &str) -> bool {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(tok.as_bytes()) {
            self.pos += tok.len();
            true
        } else {
            false
        }
    }
    fn ident(&mut self) -> Option<String> {
        self.skip_ws();
        let start = self.pos;
        if !matches!(self.bytes.get(self.pos), Some(b) if b.is_ascii_alphabetic() || *b == b'_') {
            return None;
        }
        while matches!(self.bytes.get(self.pos), Some(b) if b.is_ascii_alphanumeric() || *b == b'_')
        {
            self.pos += 1;
        }
        Some(
            std::str::from_utf8(&self.bytes[start..self.pos])
                .ok()?
                .to_string(),
        )
    }
    fn parse_or(&mut self) -> Option<i64> {
        let mut left = self.parse_and();
        while self.eat("||") {
            let right = self.parse_and();
            left = match (left, right) {
                (Some(a), Some(b)) => Some(i64::from(a != 0 || b != 0)),
                (Some(a), None) if a != 0 => Some(1),
                (None, Some(b)) if b != 0 => Some(1),
                _ => None,
            };
        }
        left
    }
    fn parse_and(&mut self) -> Option<i64> {
        let mut left = self.parse_bitor();
        while self.eat("&&") {
            let right = self.parse_bitor();
            left = match (left, right) {
                (Some(a), Some(b)) => Some(i64::from(a != 0 && b != 0)),
                (Some(0), _) | (_, Some(0)) => Some(0),
                _ => None,
            };
        }
        left
    }
    fn parse_bitor(&mut self) -> Option<i64> {
        let mut left = self.parse_bitxor();
        while self.peek() == Some(b'|') && !self.bytes[self.pos..].starts_with(b"||") {
            self.pos += 1;
            let right = self.parse_bitxor();
            left = match (left, right) {
                (Some(a), Some(b)) => Some(a | b),
                _ => None,
            };
        }
        left
    }
    fn parse_bitxor(&mut self) -> Option<i64> {
        let mut left = self.parse_bitand();
        while self.eat("^") {
            let right = self.parse_bitand();
            left = match (left, right) {
                (Some(a), Some(b)) => Some(a ^ b),
                _ => None,
            };
        }
        left
    }
    fn parse_bitand(&mut self) -> Option<i64> {
        let mut left = self.parse_equality();
        while self.peek() == Some(b'&') && !self.bytes[self.pos..].starts_with(b"&&") {
            self.pos += 1;
            let right = self.parse_equality();
            left = match (left, right) {
                (Some(a), Some(b)) => Some(a & b),
                _ => None,
            };
        }
        left
    }
    fn parse_equality(&mut self) -> Option<i64> {
        let mut left = self.parse_relational();
        loop {
            let op = if self.eat("==") {
                0
            } else if self.eat("!=") {
                1
            } else {
                break;
            };
            let right = self.parse_relational();
            left = match (left, right) {
                (Some(a), Some(b)) => Some(i64::from(if op == 0 { a == b } else { a != b })),
                _ => None,
            };
        }
        left
    }
    fn parse_relational(&mut self) -> Option<i64> {
        let mut left = self.parse_shift();
        loop {
            let op = if self.eat("<=") {
                0
            } else if self.eat(">=") {
                1
            } else if self.eat("<") {
                2
            } else if self.eat(">") {
                3
            } else {
                break;
            };
            let right = self.parse_shift();
            left = match (left, right) {
                (Some(a), Some(b)) => Some(i64::from(match op {
                    0 => a <= b,
                    1 => a >= b,
                    2 => a < b,
                    _ => a > b,
                })),
                _ => None,
            };
        }
        left
    }
    fn parse_shift(&mut self) -> Option<i64> {
        let mut left = self.parse_additive();
        loop {
            let is_left = if self.eat("<<") {
                true
            } else if self.eat(">>") {
                false
            } else {
                break;
            };
            let right = self.parse_additive();
            left = match (left, right) {
                (Some(a), Some(b)) => u32::try_from(b).ok().and_then(|amount| {
                    if is_left {
                        a.checked_shl(amount)
                    } else {
                        a.checked_shr(amount)
                    }
                }),
                _ => None,
            };
        }
        left
    }
    fn parse_additive(&mut self) -> Option<i64> {
        let mut left = self.parse_multiplicative();
        loop {
            if self.eat("+") {
                let right = self.parse_multiplicative();
                left = match (left, right) {
                    (Some(a), Some(b)) => a.checked_add(b),
                    _ => None,
                };
            } else if self.eat("-") {
                let right = self.parse_multiplicative();
                left = match (left, right) {
                    (Some(a), Some(b)) => a.checked_sub(b),
                    _ => None,
                };
            } else {
                break;
            }
        }
        left
    }
    fn parse_multiplicative(&mut self) -> Option<i64> {
        let mut left = self.parse_unary();
        loop {
            if self.eat("*") {
                let right = self.parse_unary();
                left = match (left, right) {
                    (Some(a), Some(b)) => a.checked_mul(b),
                    _ => None,
                };
            } else if self.eat("/") {
                let right = self.parse_unary();
                left = match (left, right) {
                    (Some(a), Some(b)) => a.checked_div(b),
                    _ => None,
                };
            } else if self.eat("%") {
                let right = self.parse_unary();
                left = match (left, right) {
                    (Some(a), Some(b)) => a.checked_rem(b),
                    _ => None,
                };
            } else {
                break;
            }
        }
        left
    }
    fn parse_unary(&mut self) -> Option<i64> {
        if self.depth > 64 {
            return None;
        }
        self.depth += 1;
        let out = match self.peek() {
            Some(b'!') if !self.bytes[self.pos..].starts_with(b"!=") => {
                self.pos += 1;
                self.parse_unary().map(|v| i64::from(v == 0))
            }
            Some(b'-') => {
                self.pos += 1;
                self.parse_unary().and_then(|v| v.checked_neg())
            }
            Some(b'+') => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(b'~') => {
                self.pos += 1;
                self.parse_unary().map(|v| !v)
            }
            _ => self.parse_primary(),
        };
        self.depth -= 1;
        out
    }
    fn parse_primary(&mut self) -> Option<i64> {
        match self.peek()? {
            b'(' => {
                self.pos += 1;
                let v = self.parse_or();
                if !self.eat(")") {
                    return None;
                }
                v
            }
            b if b.is_ascii_digit() => {
                let start = self.pos;
                while matches!(self.bytes.get(self.pos), Some(c) if c.is_ascii_alphanumeric() || *c == b'_')
                {
                    self.pos += 1;
                }
                let tok = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                let cleaned = tok.trim_end_matches(['u', 'U', 'l', 'L']);
                if let Some(hex) = cleaned
                    .strip_prefix("0x")
                    .or_else(|| cleaned.strip_prefix("0X"))
                {
                    i64::from_str_radix(hex, 16).ok()
                } else if cleaned.starts_with("0b") || cleaned.starts_with("0B") {
                    i64::from_str_radix(&cleaned[2..], 2).ok()
                } else if cleaned.len() > 1 && cleaned.starts_with('0') {
                    // Leading-zero literals are octal (`010` is 8): a
                    // stray 8/9 digit fails closed as invalid octal.
                    i64::from_str_radix(cleaned, 8).ok()
                } else {
                    cleaned.parse::<i64>().ok()
                }
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let name = self.ident()?;
                if name == "defined" {
                    let inner = if self.eat("(") {
                        let n = self.ident()?;
                        if !self.eat(")") {
                            return None;
                        }
                        n
                    } else {
                        self.ident()?
                    };
                    let known =
                        self.defined.contains(&inner) || self.int_defines.contains_key(&inner);
                    Some(i64::from(known))
                } else if let Some(v) = self.int_defines.get(&name) {
                    Some(*v)
                } else if self.defined.contains(&name) {
                    // Bare defined name (no int value tracked): truthy
                    // in boolean position, as before.
                    Some(1)
                } else if self.known_undefined.contains(&name) {
                    // Bare name provably `#undef`ed upstream: its
                    // preprocessor value is 0, so `#if NAME` is
                    // provably false (and `#if !NAME` / `#if NAME == 0`
                    // provably true) instead of unknown.
                    Some(0)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

/// Evaluates a `#if` condition the 450 rewrite / LightingV1 tracking
/// can prove: integer literals, `defined(NAME)`/`defined NAME`, bare
/// names (tracked int defines, then defined-ness), unary `!`, and
/// comparisons/compounds (`==`,`!=`,`<`,`>`,`<=`,`>=`,`&&`,`||` with
/// arithmetic operands) — shared by both call sites so a compound
/// condition keeps the same activity in the LightingV1 emission
/// scan and the needed-set/450 activity scan. `None` (unknown name,
/// unsupported shape) leaves the branch treated as active (the
/// pre-existing location allocation behaviour).
fn simple_preproc_cond(
    expr: &str,
    defined: &HashSet<String>,
    int_defines: &HashMap<String, i64>,
) -> Option<bool> {
    simple_preproc_cond_with_undefined(expr, defined, int_defines, &HashSet::new())
}

/// [`simple_preproc_cond`] with the caller's known-undefined set:
/// bare names in it evaluate to 0 (provable), while names in neither
/// set stay unknown (`None`).
fn simple_preproc_cond_with_undefined(
    expr: &str,
    defined: &HashSet<String>,
    int_defines: &HashMap<String, i64>,
    known_undefined: &HashSet<String>,
) -> Option<bool> {
    let expr = split_real_line_comment(expr, false).0.trim();
    if expr.is_empty() {
        return None;
    }
    let mut parser = PreprocCondParser {
        bytes: expr.as_bytes(),
        pos: 0,
        defined,
        int_defines,
        known_undefined,
        depth: 0,
    };
    let value = parser.parse_or()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return None;
    }
    Some(value != 0)
}

fn upgrade_to_naga_glsl450(
    vert_src: &str,
    frag_src: &str,
) -> (String, String, Vec<ReflectedUniformField>, usize) {
    let mut uniform_fields: Vec<ReflectedUniformField> = Vec::new();
    let mut current_offset = 0usize;
    let mut varying_locations: HashMap<String, u32> = HashMap::new();
    let mut next_varying_loc = 0u32;
    // Int defines are per-stage (like the global `const int` maps
    // below): merging both stages first-wins let the vertex `#define
    // N 2` size a fragment `g_A[N]` (or re-emit the wrong folded
    // value ahead of the fragment block) when stages disagree.
    let vert_defines_only = collect_int_defines(&[vert_src]);
    let frag_defines_only = collect_int_defines(&[frag_src]);
    // Global `const int` lengths are collected per stage and merged
    // into that stage's define environment *before* uniform sizing
    // and attribute/varying location allocation below: a
    // `const int N = 4; uniform float g_A[N];` sized through defines
    // alone reflected 16 B while the emitted block declared
    // `vec4 g_A[N]` (64 B) with every following offset wrong.
    // Branch-varying names (differing values under `#if` branches in
    // one stage) are excluded from both maps — their original
    // declarations stay in place instead of a first-branch value
    // being re-emitted for every branch.
    let (vert_consts, vert_varying) = collect_global_const_ints(&[vert_src], &vert_defines_only);
    let (frag_consts, frag_varying) = collect_global_const_ints(&[frag_src], &frag_defines_only);
    let mut vert_int_defines = vert_defines_only.clone();
    for (name, value) in &vert_consts {
        if *value >= 0 {
            vert_int_defines
                .entry(name.clone())
                .or_insert(*value as usize);
        }
    }
    let mut frag_int_defines = frag_defines_only.clone();
    for (name, value) in &frag_consts {
        if *value >= 0 {
            frag_int_defines
                .entry(name.clone())
                .or_insert(*value as usize);
        }
    }
    // Set when any sizing/location arithmetic overflows: the emitted
    // stages get an `#error` poison (see `rewrite_stage`) so the shift
    // surfaces as a shader parse error instead of a panic (debug) or
    // wrapped offsets/locations (release).
    let mut sizing_overflow = false;

    for (src, stage_int_defines) in [(vert_src, &vert_int_defines), (frag_src, &frag_int_defines)] {
        // Provable branch activity (like the define/const collectors):
        // a uniform in a provably-dead branch (`#if 0`, `#ifdef X`
        // after a definite `#undef X`, bare `#if X` with X known
        // undefined, …) contributes nothing, instead of winning the
        // first-wins dedupe below ahead of the live declaration of
        // the same name. Unknown conditions keep the legacy
        // collect-both-branches behaviour.
        let mut activity = CondActivity::new();
        for line in joined_uniform_lines(src) {
            let trimmed = line.trim();
            if let Some(kw) = directive_keyword(trimmed) {
                if matches!(kw, "if" | "ifdef" | "ifndef" | "elif" | "else" | "endif") {
                    let arg = directive_rest(trimmed, kw).unwrap_or("");
                    activity.begin_conditional(kw, arg);
                    continue;
                }
                if activity.possibly_active() {
                    if kw == "define" {
                        if let Some(rest) = directive_rest(trimmed, "define") {
                            let rest = rest.trim_start();
                            let ident_end = rest
                                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                                .unwrap_or(rest.len());
                            let name = &rest[..ident_end];
                            if is_valid_define_name(name) {
                                let function_like = rest.as_bytes().get(ident_end) == Some(&b'(');
                                let expr = if function_like {
                                    None
                                } else {
                                    let e = strip_comments(rest[ident_end..].trim()).to_string();
                                    (!e.is_empty()).then_some(e)
                                };
                                activity.note_define(
                                    name,
                                    expr.as_deref(),
                                    activity.definitely_active(),
                                );
                            }
                        }
                    } else if kw == "undef" {
                        if let Some(rest) = directive_rest(trimmed, "undef") {
                            if let Some(name) = rest.trim().split_whitespace().next() {
                                if is_valid_define_name(name) {
                                    let definite = activity.definitely_active();
                                    activity.note_undef(name, definite);
                                }
                            }
                        }
                    }
                }
                continue;
            }
            if !activity.possibly_active() {
                continue;
            }
            // Strip `/* … */` (and `//`) comments before any statement
            // split or name read: a `;`/`[`/`/` inside a block comment
            // otherwise split the statement or corrupted the declarator
            // name (`g_A /* x[y]; */` reflected a bogus field).
            // `strip_comments` blanks comments to spaces (byte length
            // preserved), so offsets still line up.
            let line = strip_comments(&line);
            // Split the line at statement boundaries first: several
            // statements can share one line (`uniform float g_A;
            // uniform float g_B`), and the whole-line parse garbled
            // the first field name into `g_A; uniform float g_B`.
            // `}` is a boundary too: a uniform after a same-line
            // closing brace (`void m(){} uniform float g_B;`) sat in
            // the segment after `}` that a `;`-only split missed, so
            // its UBO field was never reflected.
            for stmt in line.split([';', '}']) {
                let t = stmt.trim();
                if t.is_empty() {
                    continue;
                }
                if let Some(rest) = uniform_decl_rest(t) {
                    let decl = rest
                        .split("//")
                        .next()
                        .unwrap_or(rest)
                        .trim()
                        .trim_end_matches(';')
                        .trim();
                    let Some((ty, names)) = decl.split_once(char::is_whitespace) else {
                        continue;
                    };
                    if is_opaque_sampler_or_image_type(ty) {
                        // Every opaque sampler/image type (samplerCube/3D,
                        // isampler*/usampler*, shadow variants, image* storage)
                        // stays out of the std140 block: sampler-family types take
                        // the separated texture/sampler split in the rewrite
                        // below, never a UBO field.
                        continue;
                    }
                    // Grouped declarators (`uniform float g_A, g_B, g_C[4];`) each get their
                    // own UBO field; previously only the first name was reflected and the
                    // rest were silently dropped from the block.
                    for segment in split_top_level_commas(names) {
                        let raw_name = segment.split('=').next().unwrap_or("").trim().to_string();
                        let clean_name = raw_name.split('[').next().unwrap_or("").trim();
                        // Validate the identifier: a declarator whose name
                        // still carries comment residue or other junk
                        // (`g_A /`, `g_A;` fragments) must never become a
                        // UBO field.
                        if !is_ident(clean_name) {
                            continue;
                        }
                        if clean_name.is_empty()
                            || !uniform_fields
                                .iter()
                                .any(|f| f.name.split('[').next() == Some(clean_name))
                        {
                            if clean_name.is_empty() {
                                continue;
                            }
                            let (align, size) =
                                std140_align_and_size(ty, &raw_name, stage_int_defines);
                            if size == usize::MAX {
                                sizing_overflow = true;
                            }
                            current_offset = match current_offset.checked_add(align - 1) {
                                Some(v) => v & !(align - 1),
                                None => {
                                    sizing_overflow = true;
                                    usize::MAX
                                }
                            };
                            uniform_fields.push(ReflectedUniformField {
                                name: raw_name,
                                glsl_type: ty.to_string(),
                                byte_offset: current_offset,
                                byte_size: size,
                            });
                            current_offset = match current_offset.checked_add(size) {
                                Some(v) => v,
                                None => {
                                    sizing_overflow = true;
                                    usize::MAX
                                }
                            };
                        }
                    }
                }
            }
        }
    }
    let total_ubo_size = match current_offset.checked_add(15) {
        Some(v) => v & !15,
        None => {
            sizing_overflow = true;
            usize::MAX
        }
    };

    // std140 gives every array element a 16-byte stride, which `naga` only accepts for vector
    // elements. Scalar arrays (`float g_AudioSpectrum16Left[16]`) live in the block as
    // `vec4 <name>_WeArr[N]` and are copied into a private `float <name>[N]` at the top of
    // `main`, so indexing and passing the array keep working. Byte layout is unchanged.
    // Multi-dimensional scalar arrays (`float g_X[2][3]`) keep their
    // full bracket suffix on the private global, pack into a flat
    // product-sized block array (`vec4 <name>_WeArr[(2)*(3)]`), and
    // copy element-by-element with nested loops (flattened packed
    // index) — trimming trailing `]`s turned the packed length into
    // the invalid `2][3`.
    // `(name, backing vec4 type, private element type, dims)`. Bool
    // and bvec arrays pack u32-backed too: naga rejects `bool`/
    // `bvecN` array elements in a std140 block (WGSL uniforms have no
    // bool-vector representation), so `bool g_B[N]` and
    // `bvec2 g_V[N]` live in the block as `uvec4 <name>_WeArr[N]` and
    // convert back to `bool`/`bvecN` in the private copy at `main`
    // (see the `array_init` conversion below). Byte layout is the
    // same 16-byte stride either way.
    // Bool matrices (`bmatCxR`/`boolCxR`, square and non-square) pack
    // the same way: the block carries the `umatCxR` spelling (one u32
    // per bool component, same std140 column stride) and the private
    // global is the `bmatCxR` matrix, converted at `main`.
    let bool_matrix_dims = |ty: &str| -> Option<(usize, usize)> {
        let normalized = normalize_glsl_type(ty);
        normalized
            .starts_with("bmat")
            .then(|| parse_matrix_dims(normalized))
            .flatten()
    };
    let bool_matrix_backing =
        |normalized: &str| -> String { format!("umat{}", &normalized["bmat".len()..]) };
    let scalar_arrays: Vec<(String, String, String, Vec<String>)> = uniform_fields
        .iter()
        .filter_map(|f| {
            let (name, _) = f.name.split_once('[')?;
            let dims: Vec<String> = bracket_inners(&f.name)
                .into_iter()
                .map(|d| d.trim().to_string())
                .collect();
            if dims.is_empty() {
                return None;
            }
            let normalized = normalize_glsl_type(&f.glsl_type);
            let (vec, scalar): (String, String) = match normalized {
                "float" => ("vec4".into(), "float".into()),
                "int" => ("ivec4".into(), "int".into()),
                // `uint` scalar arrays hit the same naga std140 stride rejection
                // as float/int ones, so they pack into `uvec4` slots too.
                "uint" => ("uvec4".into(), "uint".into()),
                // Bool scalar/vector arrays: u32-backed `uvec4` slots
                // (a bool component is one u32 in std140).
                "bool" => ("uvec4".into(), "bool".into()),
                "bvec2" => ("uvec4".into(), "bvec2".into()),
                "bvec3" => ("uvec4".into(), "bvec3".into()),
                "bvec4" => ("uvec4".into(), "bvec4".into()),
                _ => match bool_matrix_dims(normalized) {
                    Some(_) => (bool_matrix_backing(normalized), normalized.to_string()),
                    None => return None,
                },
            };
            Some((name.to_string(), vec, scalar, dims))
        })
        .collect();

    // Scalar (non-array) bool/bvec uniforms pack u32-backed too, for
    // the same reason: a bare `bool`/`bvecN` field in the std140
    // block is rejected by naga (WGSL uniforms have no bool-vector
    // representation) at every width, not only as an array element.
    // `uint`/`uvecN` backing keeps the exact std140 layout of the
    // bool spellings (4/8/12/16-byte components), and the private
    // global below converts back at `main` like the array copy.
    // `(name, backing type, private bool-family type)`.
    let scalar_bools: Vec<(String, String, String)> = uniform_fields
        .iter()
        .filter_map(|f| {
            if f.name.contains('[') {
                return None;
            }
            let normalized = normalize_glsl_type(&f.glsl_type);
            let (backing, private): (String, String) = match normalized {
                "bool" => ("uint".into(), "bool".into()),
                "bvec2" => ("uvec2".into(), "bvec2".into()),
                "bvec3" => ("uvec3".into(), "bvec3".into()),
                "bvec4" => ("uvec4".into(), "bvec4".into()),
                // Bool matrices: `umatCxR` backing, `bmatCxR` private.
                _ => match bool_matrix_dims(normalized) {
                    Some(_) => (bool_matrix_backing(normalized), normalized.to_string()),
                    None => return None,
                },
            };
            Some((f.name.clone(), backing, private))
        })
        .collect();

    // Macro array lengths used by the block/global declarations above: the block is
    // emitted before the body (where the `#define` lives), so re-emit those defines
    // first, in sorted order. Unresolvable lengths keep the legacy behaviour.
    // Per-stage needed defines: folded/evaluated and re-emitted
    // through the owning stage's own define map (see above).
    let stage_needed_defines = |defines_only_stage: &HashMap<String, usize>,
                                int_defines_stage: &HashMap<String, usize>|
     -> Vec<(String, usize)> {
        let mut needed: Vec<(String, usize)> = Vec::new();
        for f in &uniform_fields {
            // Every bracket dimension names lengths (`a[ROWS][COLS]`): a
            // define referenced only by a trailing dimension must still
            // be re-emitted ahead of the block.
            for len in bracket_inners(&f.name) {
                if len.parse::<usize>().is_err() {
                    // The bracket text is an expression (`COUNT + 2`, `(COUNT)`): fold it
                    // through the collected defines, and re-emit every define it names so
                    // the folded length (and the original expression text) resolves in the
                    // block emitted ahead of the defining `#define` in the body.
                    if eval_int_expr_usize_map(len, int_defines_stage)
                        .and_then(|v| usize::try_from(v).ok())
                        .is_some()
                    {
                        for token in len.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                            if token.is_empty() {
                                continue;
                            }
                            if let Some(&v) = defines_only_stage.get(token) {
                                if !needed.iter().any(|(n, _)| n == token) {
                                    needed.push((token.to_string(), v));
                                }
                            }
                        }
                    }
                }
            }
        }
        needed.sort();
        needed
    };
    let mut vert_needed_defines = stage_needed_defines(&vert_defines_only, &vert_int_defines);
    let mut frag_needed_defines = stage_needed_defines(&frag_defines_only, &frag_int_defines);
    // Each stage's OWN needed-define names (before the cross-stage
    // union below): the cross-form dedupe after the const union
    // prefers a stage's own form when the same name arrives as a
    // needed define in one stage and a needed const in the other.
    let vert_own_define_names: HashSet<String> =
        vert_needed_defines.iter().map(|(n, _)| n.clone()).collect();
    let frag_own_define_names: HashSet<String> =
        frag_needed_defines.iter().map(|(n, _)| n.clone()).collect();
    // The UBO block (and the packed scalar-array globals) are SHARED:
    // emitted ahead of BOTH stage bodies with the same bracket-length
    // text, so a size define resolved in only one stage's source must
    // still be emitted in the other stage — otherwise the shared
    // block references an undefined macro there. Emit the UNION of
    // both stages' needed defines in both stages; a stage's own clean
    // value wins when both stages resolve the name (per-stage values
    // above), the other stage's value fills only stages that lack it.
    for (name, value) in frag_needed_defines.clone() {
        if !vert_needed_defines.iter().any(|(n, _)| n == &name) {
            vert_needed_defines.push((name, value));
        }
    }
    for (name, value) in vert_needed_defines.clone() {
        if !frag_needed_defines.iter().any(|(n, _)| n == &name) {
            frag_needed_defines.push((name, value));
        }
    }
    vert_needed_defines.sort();
    frag_needed_defines.sort();
    // Global `const int` array lengths (not `#define`): the block and
    // the packed scalar-array globals are emitted ahead of the body,
    // so a length referencing a `const int N = …;` declared later in
    // the source would be used before declaration. Re-emit those
    // const definitions (as literal values) ahead of the block too;
    // the rewrite strips the original declarations (see the per-stage
    // needed-name sets below) so no duplicate remains. The values are
    // per stage: a stage whose `N` differs (or is branch-varying, in
    // which case it is in neither map and its original declarations
    // stay in place unstripped) re-emits only its own clean value.
    let stage_needed_consts = |consts: &HashMap<String, i64>,
                               defines_only_stage: &HashMap<String, usize>|
     -> Vec<(String, i64)> {
        let mut needed: Vec<(String, i64)> = Vec::new();
        for f in &uniform_fields {
            for inner in bracket_inners(&f.name) {
                for token in inner.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                    if token.is_empty() || defines_only_stage.contains_key(token) {
                        continue;
                    }
                    if let Some(&value) = consts.get(token) {
                        if !needed.iter().any(|(n, _)| n == token) {
                            needed.push((token.to_string(), value));
                        }
                    }
                }
            }
        }
        needed.sort();
        needed
    };
    let mut vert_needed_consts = stage_needed_consts(&vert_consts, &vert_defines_only);
    let mut frag_needed_consts = stage_needed_consts(&frag_consts, &frag_defines_only);
    let vert_own_const_names: HashSet<String> =
        vert_needed_consts.iter().map(|(n, _)| n.clone()).collect();
    let frag_own_const_names: HashSet<String> =
        frag_needed_consts.iter().map(|(n, _)| n.clone()).collect();
    // Shared-block union, like the defines above: emit each stage's
    // needed size consts in BOTH stages (the block is ahead of both
    // bodies), preferring a stage's own clean value. A name that is
    // branch-varying in the target stage is NOT filled from the other
    // stage — its conditional originals stay in place there (see the
    // branch-varying note above) instead of being stripped for a
    // single re-emitted value.
    for (name, value) in frag_needed_consts.clone() {
        if !vert_needed_consts.iter().any(|(n, _)| n == &name) && !vert_varying.contains(&name) {
            vert_needed_consts.push((name, value));
        }
    }
    for (name, value) in vert_needed_consts.clone() {
        if !frag_needed_consts.iter().any(|(n, _)| n == &name) && !frag_varying.contains(&name) {
            frag_needed_consts.push((name, value));
        }
    }
    vert_needed_consts.sort();
    frag_needed_consts.sort();
    // Cross-form dedupe: the same name can arrive as a needed define
    // (unioned from the other stage) AND a needed const (unioned the
    // other way) — e.g. vertex `#define N 2` with fragment
    // `const int N = 3;`. Emitting both in one stage breaks (the
    // macro expands inside the const declaration). Prefer the
    // stage's OWN form (its body stripping follows the kept form:
    // a kept define strips the body's `#define`, a kept const strips
    // the body's declaration); with both or neither own, prefer the
    // const — a body `#define` after the emitted const is harmless,
    // while a body const declaration after an emitted define is not.
    // Either way a name is never emitted in both forms in one stage.
    let dedupe_cross_forms = |defines: &mut Vec<(String, usize)>,
                              consts: &mut Vec<(String, i64)>,
                              own_defines: &HashSet<String>,
                              own_consts: &HashSet<String>| {
        let const_names: HashSet<String> = consts.iter().map(|(n, _)| n.clone()).collect();
        defines.retain(|(n, _)| {
            !(const_names.contains(n) && !(own_defines.contains(n) && !own_consts.contains(n)))
        });
        let define_names: HashSet<String> = defines.iter().map(|(n, _)| n.clone()).collect();
        consts.retain(|(n, _)| {
            !(define_names.contains(n) && !(own_consts.contains(n) && !own_defines.contains(n)))
        });
    };
    dedupe_cross_forms(
        &mut vert_needed_defines,
        &mut vert_needed_consts,
        &vert_own_define_names,
        &vert_own_const_names,
    );
    dedupe_cross_forms(
        &mut frag_needed_defines,
        &mut frag_needed_consts,
        &frag_own_define_names,
        &frag_own_const_names,
    );
    let vert_needed_names: std::collections::HashSet<String> =
        vert_needed_consts.iter().map(|(n, _)| n.clone()).collect();
    let frag_needed_names: std::collections::HashSet<String> =
        frag_needed_consts.iter().map(|(n, _)| n.clone()).collect();
    // The folded values above are re-emitted ahead of the UBO block; the original
    // (expression) `#define NAME (... * ...)` lines still sit in the body, and
    // naga's preprocessor rejects a second, different definition of the same
    // macro. Strip those original lines from each stage (by exact name) so the
    // folded definition is the only one.
    let vert_needed_define_names: std::collections::HashSet<String> =
        vert_needed_defines.iter().map(|(n, _)| n.clone()).collect();
    let frag_needed_define_names: std::collections::HashSet<String> =
        frag_needed_defines.iter().map(|(n, _)| n.clone()).collect();

    // Nonstandard sampler names get deterministic slots past the standard 0..15 range
    // (shared by both stages); defaulting them to slot 0 collided with `g_Texture0`.
    let extra_sampler_slots = we_extra_sampler_slots(&[vert_src, frag_src]);

    let rewrite_stage = |src: &str,
                         is_vert: bool,
                         varying_locs: &mut HashMap<String, u32>,
                         next_loc: &mut u32,
                         stage_needed_consts: &[(String, i64)],
                         stage_needed_names: &std::collections::HashSet<String>,
                         stage_needed_defines: &[(String, usize)],
                         stage_needed_define_names: &std::collections::HashSet<String>,
                         stage_int_defines: &HashMap<String, usize>|
     -> String {
        let mut out = String::from("#version 450\n");
        for (name, value) in stage_needed_defines {
            out.push_str(&format!("#define {name} {value}\n"));
        }
        for (name, value) in stage_needed_consts {
            out.push_str(&format!("const int {name} = {value};\n"));
        }
        if !uniform_fields.is_empty() {
            out.push_str("layout(std140, set = 0, binding = 0) uniform WePassUniformBlock {\n");
            for f in &uniform_fields {
                let packed = scalar_arrays
                    .iter()
                    .find(|(name, _, _, _)| f.name.split('[').next() == Some(name.as_str()));
                let packed_bool = scalar_bools.iter().find(|(name, _, _)| name == &f.name);
                match packed_bool {
                    Some((name, backing, _)) => {
                        out.push_str(&format!("    {backing} {name}_WePack;\n"));
                    }
                    None => match packed {
                        Some((name, vec, _, dims)) => {
                            // Flat packed array: size is the product of
                            // the dimension expressions (a single
                            // dimension keeps its bare length text).
                            let len = dims
                                .iter()
                                .map(|d| format!("({d})"))
                                .collect::<Vec<_>>()
                                .join("*");
                            let len = if dims.len() == 1 {
                                dims[0].clone()
                            } else {
                                len
                            };
                            out.push_str(&format!("    {vec} {name}_WeArr[{len}];\n"));
                        }
                        None => out.push_str(&format!(
                            "    {} {};\n",
                            normalize_glsl_type(&f.glsl_type),
                            f.name
                        )),
                    },
                }
            }
            out.push_str("};\n");
            for (name, _, scalar, dims) in &scalar_arrays {
                let suffix: String = dims.iter().map(|d| format!("[{d}]")).collect();
                out.push_str(&format!("{scalar} {name}{suffix};\n"));
            }
            for (name, _, private) in &scalar_bools {
                out.push_str(&format!("{private} {name};\n"));
            }
        }
        // Backing-slot -> private-element conversion for one packed
        // element expression. Bool vectors compare against a zero
        // uvec (nonzero u32 = true, the std140 bool encoding);
        // scalar bool casts through `bool(…)`; numeric scalars read
        // `.x` directly as before.
        let packed_elem = |name: &str, scalar: &str, idx: &str| -> String {
            let slot = format!("{name}_WeArr[{idx}]");
            match scalar {
                "bool" => format!("bool({slot}.x)"),
                "bvec2" => format!("({slot}.xy != uvec2(0u))"),
                "bvec3" => format!("({slot}.xyz != uvec3(0u))"),
                "bvec4" => format!("({slot} != uvec4(0u))"),
                // Bool matrix element: build the private `bmatCxR`
                // from per-column zero comparisons against the
                // `umatCxR` backing slot.
                _ if bool_matrix_dims(scalar).is_some() => {
                    let (cols, rows) = bool_matrix_dims(scalar).unwrap_or((0, 0));
                    let columns: Vec<String> = (0..cols)
                        .map(|c| {
                            if rows == 1 {
                                format!("({slot}[{c}] != 0u)")
                            } else {
                                format!("({slot}[{c}] != uvec{rows}(0u))")
                            }
                        })
                        .collect();
                    format!("{scalar}({})", columns.join(", "))
                }
                _ => format!("{slot}.x"),
            }
        };
        let array_init: String = scalar_arrays
            .iter()
            .map(|(name, _, scalar, dims)| {
                if dims.len() == 1 {
                    let len = &dims[0];
                    let elem = packed_elem(name, scalar, "we_i");
                    format!(
                        "for (int we_i = 0; we_i < {len}; ++we_i) {{ {name}[we_i] = {elem}; }}\n"
                    )
                } else {
                    // Nested loops over every dimension, copying via
                    // the flattened packed index
                    // `((we_i0 * (d1) + we_i1) * (d2) + …)`.
                    let loops: String = dims
                        .iter()
                        .enumerate()
                        .map(|(k, d)| format!("for (int we_i{k} = 0; we_i{k} < {d}; ++we_i{k}) "))
                        .collect();
                    let idx: String = (0..dims.len()).map(|k| format!("[we_i{k}]")).collect();
                    let mut flat = String::from("we_i0");
                    for k in 1..dims.len() {
                        flat = format!("{flat} * ({}) + we_i{k}", dims[k]);
                    }
                    let elem = packed_elem(name, scalar, &flat);
                    format!("{loops}{{ {name}{idx} = {elem}; }}\n")
                }
            })
            .collect();
        // Scalar bool/bvec backing conversions ride the same
        // main-entry init block: `bool(name_WePack)`, and bool
        // vectors compare against the zero uvec (nonzero u32 = true,
        // the std140 bool encoding), mirroring `packed_elem`.
        let scalar_bool_init: String = scalar_bools
            .iter()
            .map(|(name, _, private)| {
                let slot = format!("{name}_WePack");
                // Bool matrix: assign per column (a `bmatCxR` column
                // is a `bvecR`, or a scalar bool when R == 1).
                if let Some((cols, rows)) = bool_matrix_dims(private) {
                    let assigns: Vec<String> = (0..cols)
                        .map(|c| {
                            if rows == 1 {
                                format!("{name}[{c}] = ({slot}[{c}] != 0u);\n")
                            } else {
                                format!("{name}[{c}] = ({slot}[{c}] != uvec{rows}(0u));\n")
                            }
                        })
                        .collect();
                    assigns.concat()
                } else {
                    let conv = match private.as_str() {
                        "bool" => format!("bool({slot})"),
                        "bvec2" => format!("({slot} != uvec2(0u))"),
                        "bvec3" => format!("({slot} != uvec3(0u))"),
                        "bvec4" => format!("({slot} != uvec4(0u))"),
                        _ => slot,
                    };
                    format!("{name} = {conv};\n")
                }
            })
            .collect();
        let array_init = format!("{array_init}{scalar_bool_init}");
        let mut main_pending = !array_init.is_empty();
        let mut in_main_signature = false;
        // A lone `void` at end of line may be `main` split onto the
        // next line (`void\nmain() {`): remembered for one line.
        let mut main_void_pending = false;
        // `(start, end)` byte range of a `void main(` head in `s`
        // (whitespace-flexible): `start` is the `void` token, `end`
        // is just past the `(`.
        let main_head_bounds_from =
            |s: &str, starts_in_block_comment: bool| -> Option<(usize, usize)> {
                // Comment-aware scan: a `void main(){` inside a `//` or
                // `/* */` comment (or a string literal) is not the entry
                // point head — matching it injected the array-init block
                // at the comment and left the real head unhandled. Comments
                // between the head tokens (`void/**/main`, `void /*x*/ main
                // /*y*/ ()`) count as separators, and the scan may start
                // inside a multi-line block comment (callers pass the
                // per-line start state for the sequential lines).
                fn skip_sep(s: &str, mut pos: usize) -> Option<usize> {
                    let bytes = s.as_bytes();
                    loop {
                        match bytes.get(pos) {
                            Some(b) if b.is_ascii_whitespace() => pos += 1,
                            Some(b'/') if bytes.get(pos + 1) == Some(&b'/') => {
                                match bytes[pos..].iter().position(|&b| b == b'\n') {
                                    Some(rel) => pos += rel + 1,
                                    None => return Some(bytes.len()),
                                }
                            }
                            Some(b'/') if bytes.get(pos + 1) == Some(&b'*') => {
                                match s[pos + 2..].find("*/") {
                                    Some(rel) => pos += 2 + rel + 2,
                                    None => return None,
                                }
                            }
                            _ => return Some(pos),
                        }
                    }
                }
                let bytes = s.as_bytes();
                let (mut i, mut in_line_comment, mut in_block_comment, mut in_string) =
                    (0usize, false, starts_in_block_comment, false);
                while i < bytes.len() {
                    let b = bytes[i];
                    if in_line_comment {
                        if b == b'\n' {
                            in_line_comment = false;
                        }
                        i += 1;
                        continue;
                    }
                    if in_block_comment {
                        if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                            in_block_comment = false;
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if in_string {
                        match b {
                            b'\\' => i += 2,
                            b'"' => {
                                in_string = false;
                                i += 1;
                            }
                            _ => i += 1,
                        }
                        continue;
                    }
                    match b {
                        b'/' if bytes.get(i + 1) == Some(&b'/') => {
                            in_line_comment = true;
                            i += 2;
                        }
                        b'/' if bytes.get(i + 1) == Some(&b'*') => {
                            in_block_comment = true;
                            i += 2;
                        }
                        b'"' => {
                            in_string = true;
                            i += 1;
                        }
                        _ if b == b'v' && s[i..].starts_with("void") => {
                            let start = i;
                            let before_ok = start == 0
                                || !s[..start]
                                    .chars()
                                    .next_back()
                                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
                            let mut matched = None;
                            if before_ok {
                                // At least one separator (whitespace or a
                                // comment) must separate `void` from `main`.
                                if let Some(p1) = skip_sep(s, start + 4)
                                    .filter(|&p| p > start + 4)
                                    .filter(|&p| s[p..].starts_with("main"))
                                {
                                    let boundary_ok = bytes.get(p1 + 4).is_some_and(|&c| {
                                        !(c.is_ascii_alphanumeric() || c == b'_')
                                    });
                                    if boundary_ok {
                                        if let Some(p2) =
                                            skip_sep(s, p1 + 4).filter(|&p| s[p..].starts_with('('))
                                        {
                                            matched = Some((start, p2 + 1));
                                        }
                                    }
                                }
                            }
                            if let Some(m) = matched {
                                return Some(m);
                            }
                            i += 4;
                        }
                        _ => i += 1,
                    }
                }
                None
            };
        let main_head_bounds = |s: &str| main_head_bounds_from(s, false);
        let main_head_end = |s: &str| main_head_bounds(s).map(|(_, e)| e);
        // Byte-preserving mask of a line's comments/string literals
        // (every masked byte becomes a space, code bytes verbatim), so
        // main-head/brace searches on the mask carry the same offsets
        // as the original line. `starts_in_block_comment` carries a
        // multi-line `/* … */` started on an earlier line.
        let mask_comments_strings = |s: &str, starts_in_block_comment: bool| -> String {
            let bytes = s.as_bytes();
            let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
            let (mut i, mut in_block, mut in_line, mut in_string) =
                (0usize, starts_in_block_comment, false, false);
            while i < bytes.len() {
                let b = bytes[i];
                if in_block {
                    if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        out.push(b' ');
                        out.push(b' ');
                        i += 2;
                        in_block = false;
                    } else {
                        out.push(if b == b'\n' { b'\n' } else { b' ' });
                        i += 1;
                    }
                    continue;
                }
                if in_line {
                    out.push(if b == b'\n' { b'\n' } else { b' ' });
                    if b == b'\n' {
                        in_line = false;
                    }
                    i += 1;
                    continue;
                }
                if in_string {
                    out.push(b' ');
                    match b {
                        b'\\' => {
                            if i + 1 < bytes.len() {
                                out.push(b' ');
                                i += 2;
                            } else {
                                i += 1;
                            }
                        }
                        b'"' | b'\n' => {
                            in_string = false;
                            i += 1;
                        }
                        _ => i += 1,
                    }
                    continue;
                }
                match b {
                    b'/' if bytes.get(i + 1) == Some(&b'/') => {
                        out.push(b' ');
                        out.push(b' ');
                        i += 2;
                        in_line = true;
                    }
                    b'/' if bytes.get(i + 1) == Some(&b'*') => {
                        out.push(b' ');
                        out.push(b' ');
                        i += 2;
                        in_block = true;
                    }
                    b'"' => {
                        out.push(b' ');
                        i += 1;
                        in_string = true;
                    }
                    _ => {
                        out.push(b);
                        i += 1;
                    }
                }
            }
            String::from_utf8(out)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
        };
        // Whether trimmed `s` ends with `word` as a whole word.
        let ends_with_word = |s: &str, word: &str| -> bool {
            s.strip_suffix(word).is_some_and(|pre| {
                pre.is_empty()
                    || pre.ends_with(char::is_whitespace)
                    || pre.ends_with(['{', '}', ';', ')'])
            })
        };

        let mut attr_loc = 0u32;
        // Checked location arithmetic below saturates here and poisons
        // the stage output with `#error` (a downstream parse error)
        // instead of panicking/wrapping on huge array dimensions.
        let mut location_overflow = false;
        let src_lines: Vec<&str> = src.lines().collect();
        // Brace depth before each physical line (comments stripped):
        // global `const int` stripping below must not touch a
        // function-local shadow of the same name.
        let mut depth_before: Vec<i32> = Vec::with_capacity(src_lines.len() + 1);
        // Whole-source masked text (block-comment state carried across
        // lines), kept for the join/directive tests below: braces and
        // directives inside a multi-line `/* … */` are comment text,
        // not code. Lines stay aligned 1:1 with `src_lines`.
        let masked_src = strip_comments(src);
        let masked_src_lines: Vec<&str> = masked_src.lines().collect();
        {
            // Depth counted on the masked text.
            let mut d = 0i32;
            for (idx, l) in src_lines.iter().enumerate() {
                depth_before.push(d);
                let code = masked_src_lines.get(idx).copied().unwrap_or(l);
                d += code.matches('{').count() as i32 - code.matches('}').count() as i32;
            }
            depth_before.push(d);
        }
        // Whether each physical line starts inside a `/* … */` comment
        // (state carried across lines, string-aware): a `void main(){`
        // on a continuation line of a multi-line block comment is
        // comment text, not the entry head.
        let mut line_starts_in_block_comment: Vec<bool> = Vec::with_capacity(src_lines.len());
        {
            let (mut in_block, mut in_string) = (false, false);
            for l in &src_lines {
                line_starts_in_block_comment.push(in_block);
                let bytes = l.as_bytes();
                let mut i = 0usize;
                while i < bytes.len() {
                    let b = bytes[i];
                    if in_block {
                        if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                            in_block = false;
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if in_string {
                        match b {
                            b'\\' => i += 2,
                            b'"' => {
                                in_string = false;
                                i += 1;
                            }
                            _ => i += 1,
                        }
                        continue;
                    }
                    match b {
                        b'/' if bytes.get(i + 1) == Some(&b'/') => break,
                        b'/' if bytes.get(i + 1) == Some(&b'*') => {
                            in_block = true;
                            i += 2;
                        }
                        b'"' => {
                            in_string = true;
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
                in_string = false;
            }
        }
        // Same-line remainders queued by the varying/attribute rewrites
        // (statement split, like the uniform branch): the rest of the
        // physical line re-enters the loop as its own logical line
        // instead of being truncated/leaked by the declaration branch.
        // The first bool marks a chunk requeued by the uniform branch
        // itself: it must not re-enter that branch (a chunk like
        // `void main() { uniform …;` would loop with no progress),
        // while declaration chunks requeued there still convert. The
        // second bool is the chunk's block-comment start state (only
        // the first chunk of a split line can start inside a `/* … */`
        // carried from earlier lines; later chunks start right after a
        // code separator), so requeued chunks mask identically to the
        // physical line they came from.
        let mut pending_lines: std::collections::VecDeque<(String, usize, bool, bool)> =
            std::collections::VecDeque::new();
        // Wrapped declaration broken by an intervening `#directive`
        // line (see the join below): the accumulated pre-directive text
        // whose post-directive declarators resume once the directive
        // (or the `#endif` closing an intervening conditional) has
        // passed, via a type-only prefix so already-emitted
        // declarators are not emitted twice.
        let mut join_resume: Option<String> = None;
        let mut resume_armed = false;
        let mut resume_cond_depth = 0i32;
        // A resumed segment is currently open (applied but
        // unterminated, or left unterminated by the pre-directive
        // break): branch directives arm the next segment while it is
        // open, and a segment terminated inside a branch keeps the
        // saved prefix for the other branches.
        let mut resume_segment_open = false;
        // `main` remainder split off by the injection prefix handling
        // below: processed only when the pending queue is empty, so
        // every declaration chunk requeued from the prefix (uniform
        // branch remainders) converts ahead of it.
        let mut deferred_main: Option<(String, usize)> = None;
        // Simple `#if` activity frames `(parent_active, active, taken)`:
        // locations are allocated only for active branches (see the
        // varying branch).
        let mut cond_frames: Vec<(bool, bool, bool)> = Vec::new();
        let mut defined_macros: HashSet<String> = HashSet::new();
        // Sequential per-stage int-define values for activity checks
        // (`#if NAME` truthiness): updated in walk order on active
        // `#define`/`#undef` lines only — the global `defines_only`
        // union (both stages, any position, dead branches) must not
        // decide `#ifdef`/`#ifndef`/`#if defined(...)` activity.
        let mut seq_int_defines: HashMap<String, i64> = HashMap::new();
        let mut line_idx = 0usize;
        while line_idx < src_lines.len() || !pending_lines.is_empty() || deferred_main.is_some() {
            let mut logical_start = line_idx;
            let mut from_uniform_requeue = false;
            let mut from_requeue_chunk = false;
            let mut chunk_starts_in_block_override = false;
            let mut first_text: String = if let Some((pend, ls, skip_uniform, starts_in_block)) =
                pending_lines.pop_front()
            {
                logical_start = ls;
                from_uniform_requeue = skip_uniform;
                from_requeue_chunk = true;
                chunk_starts_in_block_override = starts_in_block;
                pend
            } else if let Some((pend, ls)) = deferred_main.take() {
                logical_start = ls;
                from_requeue_chunk = true;
                pend
            } else {
                let text = src_lines[line_idx].to_string();
                line_idx += 1;
                text
            };
            // Resume a directive-broken wrapped declaration: once the
            // intervening directive (or the `#endif` closing it) has
            // passed, the next fresh physical line prepends the
            // type-only prefix of the pre-directive text, so its
            // declarators convert with locations continuing from the
            // pre-directive declarators instead of leaking bare.
            let mut resume_applied = false;
            if !from_requeue_chunk && resume_armed {
                // Never prefix a directive line itself: it keeps its
                // directive recognition below (and the handler there
                // re-arms per its keyword).
                if !first_text.trim_start().starts_with('#') {
                    if let Some(acc) = &join_resume {
                        // Slice the prefix at the last statement
                        // boundary: a same-line preceding statement
                        // (`float g; uniform …`) carried in the
                        // pre-directive text must not be re-emitted
                        // with the resumed declarators.
                        // Const-int heads resume through the `int` token
                        // (mirroring the collector): `resumed_decl_prefix`
                        // is shaped for storage heads and reads the first
                        // declarator as the type after `const`, which
                        // would duplicate it on the resumed line.
                        let masked_acc = strip_comments(acc);
                        let tail_seg_start = masked_acc.rfind([';', '}']).map_or(0, |at| at + 1);
                        let raw_tail = &masked_acc[tail_seg_start..];
                        let lead = raw_tail.len() - raw_tail.trim_start().len();
                        let tail = raw_tail.trim_start();
                        let full = match const_int_decl_rest(tail) {
                            Some(rest) => {
                                let mut p = masked_acc[tail_seg_start
                                    ..tail_seg_start + lead + (tail.len() - rest.len())]
                                    .to_string();
                                p.push(' ');
                                p
                            }
                            None => resumed_decl_prefix(&masked_acc).unwrap_or_else(|| acc.clone()),
                        };
                        let seg_start = full.rfind([';', '}']).map_or(0, |at| at + 1);
                        let prefix = &full[seg_start..];
                        first_text = format!("{prefix}{first_text}");
                        resume_applied = true;
                        resume_segment_open = true;
                    }
                    resume_armed = false;
                }
            }
            // Grouped varying declarations split after a comma across
            // lines (`varying vec4 a,\n b;`): accumulate the continuation
            // lines (comments stripped per line) until the terminating
            // `;`, so every declarator gets its layout line instead of
            // the tail leaking into the body as a bare `b;`. Pending
            // same-line remainders take this same joining path: a
            // remainder starting a wrapped varying/uniform declaration
            // (`attribute …; varying vec2 a,\n b;`) joins its
            // continuation lines instead of orphaning `b;`.
            let line_owned: String = {
                let first = first_text.trim();
                // Comment-aware `//` split (block-aware, carried-over
                // block state via the per-line starts / chunk override):
                // a naive `split("//")` truncated code after a `//`
                // inside a `/* … */` span on the starter line.
                let first_starts_in_block = if from_requeue_chunk {
                    chunk_starts_in_block_override
                } else {
                    line_starts_in_block_comment
                        .get(logical_start)
                        .copied()
                        .unwrap_or(false)
                };
                let (first_code_full, _) = split_real_line_comment(first, first_starts_in_block);
                let first_code = first_code_full.trim();
                // Masked first line for the starter tests below: a
                // block-comment-led line (`/*c*/ varying vec4 a,`) read
                // `/*c*/` as the first token under the `//`-only strip, so
                // `wrapped_decl_starter`/`unterminated_uniform_start`
                // missed the wrap and orphaned the continuation declarator.
                // Mask with the line's carried-over block state (a
                // per-line strip starting outside the block misreads a
                // continuation line's closing `*/` as code).
                let masked_first_code = mask_comments_strings(first_code, first_starts_in_block)
                    .trim()
                    .to_string();
                // ALL wrapped attribute/varying/in/out declarations join
                // (after comma, type, keyword, or qualifiers-only), by
                // the shared rule `attribute_declarations` reflects
                // locations with: joining only comma-ended lines leaked
                // `varying vec4\n v_X;` as a bare `v_X;`, and split
                // `in mat4\n m;` advanced 1 location here vs 4 in
                // reflection (location collision). `flat …` prefixes
                // count too (precision-only stripping missed them).
                let is_varying_start =
                    wrapped_decl_starter(&masked_first_code, &["varying", "in", "out"]);
                // Wrapped `uniform` declarations join the same way
                // (`uniform vec4 g_A,\n g_B;`): the first line is
                // dropped with the UBO uniforms below, so without
                // joining, the continuation leaked into the 450 body
                // as a bare `g_B;` (and the collection scan missed it).
                // A uniform starter after another statement on the same
                // line (`float g = 1.0; uniform vec4 g_A,`) joins too:
                // scan the segment after the last `;` like the other
                // passes, and run until that segment terminates.
                let is_uniform_start = unterminated_uniform_start(&masked_first_code);
                let is_attribute_start =
                    wrapped_decl_starter(&masked_first_code, &["attribute", "in"]);
                // Wrapped global `const int` declarations join too
                // (`const int A = 1,\n N = 4;`, after a same-line
                // statement): the needed-const strip below runs on
                // this logical line, so without joining it stripped
                // only the first physical line's declarators.
                let is_const_start = unterminated_const_int_start(&masked_first_code);
                if ((is_varying_start || is_attribute_start) && !masked_first_code.contains(';'))
                    || is_uniform_start
                    || is_const_start
                {
                    let uniform_only = is_uniform_start && !is_varying_start && !is_attribute_start;
                    let const_only = is_const_start
                        && !is_varying_start
                        && !is_attribute_start
                        && !is_uniform_start;
                    let mut acc = first_code.to_string();
                    let mut j = line_idx;
                    let mut broke_at_directive = false;
                    while j < src_lines.len()
                        && if uniform_only {
                            unterminated_uniform_start(&mask_comments_strings(
                                &acc,
                                first_starts_in_block,
                            ))
                        } else if const_only {
                            unterminated_const_int_start(&mask_comments_strings(
                                &acc,
                                first_starts_in_block,
                            ))
                        } else {
                            // Masked terminator search with the starter
                            // line's carried-over block state: a `;`
                            // inside a block comment accumulated into
                            // the declaration does not terminate it.
                            !mask_comments_strings(&acc, first_starts_in_block).contains(';')
                        }
                    {
                        // Directive break (like `joined_uniform_lines`):
                        // a `#…` continuation line is never folded into
                        // the declarator list. The pre-directive text is
                        // processed now, the directive next round, and
                        // joining resumes after it (see `join_resume`).
                        let cont_masked = masked_src_lines.get(j).copied().unwrap_or(src_lines[j]);
                        if cont_masked.trim().starts_with('#') {
                            broke_at_directive = true;
                            break;
                        }
                        let cont = src_lines[j].trim();
                        // Block-aware `//` split with this continuation
                        // line's carried-over block state (see the
                        // starter line above).
                        let (cont_code_full, _) = split_real_line_comment(
                            cont,
                            line_starts_in_block_comment
                                .get(j)
                                .copied()
                                .unwrap_or(false),
                        );
                        let cont_code = cont_code_full.trim();
                        acc.push(' ');
                        acc.push_str(cont_code);
                        j += 1;
                    }
                    if broke_at_directive {
                        join_resume = Some(acc.clone());
                        resume_armed = false;
                        resume_segment_open = true;
                        resume_cond_depth = 0;
                    }
                    line_idx = j;
                    acc
                } else {
                    first_text
                }
            };
            let line: &str = &line_owned;
            let t = line.trim();
            // Comment/string-masked twin of this line for `main`
            // detection: a head inside a (possibly multi-line) block
            // comment must not trigger the array-init injection, and
            // braces/semicolons inside trailing comments must not be
            // read as the body brace. Byte offsets match `line`.
            // Fresh physical lines carry their computed start state;
            // requeued chunks carry the start state recorded when they
            // were split from their physical line (only a split line's
            // first chunk can start inside a block comment).
            let chunk_starts_in_block = if from_requeue_chunk {
                chunk_starts_in_block_override
            } else {
                line_starts_in_block_comment
                    .get(logical_start)
                    .copied()
                    .unwrap_or(false)
            };
            let masked_line = mask_comments_strings(line, chunk_starts_in_block);
            let masked_t_owned = masked_line.trim().to_string();
            let masked_t: &str = &masked_t_owned;
            // A resumed segment that terminated on this line closes:
            // at conditional depth 0 the declaration is complete and
            // the saved prefix is dropped; inside a branch it is kept
            // (cloned) for the alternative branches.
            if resume_applied && masked_line.contains(';') {
                resume_segment_open = false;
                resume_armed = false;
                if resume_cond_depth == 0 {
                    join_resume = None;
                }
            }
            // Track simple `#if` activity so varying locations allocate
            // only in active branches: a `#if 0` fragment varying used
            // to consume a location and shift every shared input after
            // it (mismatched zero-init). Unprovable conditions stay
            // active (the old behaviour).
            let mut inactive_branch = cond_frames.iter().any(|f| !f.1);
            // Directive tracking (`cond_frames`/`defined_macros` activity
            // plus the resume state below) runs on the comment/string-
            // MASKED line: a `#if`/`#define`/`#endif` inside a block
            // comment (or a `#` in a string) must not push/pop activity
            // frames or register macros — the raw `t` read it as a real
            // directive and corrupted every later location allocation.
            if let Some(directive) = masked_t.strip_prefix('#') {
                let directive = directive.trim_start();
                let kw_end = directive
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(directive.len());
                let kw = &directive[..kw_end];
                let arg = directive[kw_end..].trim();
                // Advance a pending directive-broken declaration's
                // resume state (see `join_resume`): resume arms after a
                // non-conditional directive, or after the `#endif`
                // closing an intervening conditional (or one opened
                // before the declaration starter); it stays suspended
                // inside the conditional in between.
                if join_resume.is_some() {
                    // Segment-prefix stack active in branches: the
                    // saved prefix resumes declarators in EVERY branch
                    // segment (cloned at each application, never
                    // taken), so `#if`/`#else` declarators keep their
                    // declarations — and dense locations in active
                    // branches — instead of leaking bare. A conditional
                    // directive closes the current segment; `#else` /
                    // `#elif` always arm the alternative, `#endif`
                    // arms when a segment was open or the outermost
                    // conditional closed, and a nested opening arms
                    // only while a segment is open.
                    match kw {
                        "if" | "ifdef" | "ifndef" => {
                            resume_cond_depth += 1;
                            if resume_segment_open {
                                resume_armed = true;
                            }
                            resume_segment_open = false;
                        }
                        "elif" | "else" => {
                            resume_armed = true;
                            resume_segment_open = false;
                        }
                        "endif" => {
                            if resume_cond_depth > 0 {
                                resume_cond_depth -= 1;
                            }
                            if resume_segment_open || resume_cond_depth == 0 {
                                resume_armed = true;
                            }
                            resume_segment_open = false;
                        }
                        _ => {
                            if resume_segment_open || resume_cond_depth == 0 {
                                resume_armed = true;
                            }
                        }
                    }
                }
                match kw {
                    "if" | "ifdef" | "ifndef" => {
                        let parent_active = !inactive_branch;
                        let first_word = arg
                            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                            .next()
                            .unwrap_or("");
                        let cond = match kw {
                            "ifdef" => Some(defined_macros.contains(first_word)),
                            "ifndef" => Some(!defined_macros.contains(first_word)),
                            _ => simple_preproc_cond(arg, &defined_macros, &seq_int_defines),
                        };
                        let active = parent_active && cond.unwrap_or(true);
                        cond_frames.push((parent_active, active, active));
                    }
                    "elif" => {
                        if let Some(f) = cond_frames.last_mut() {
                            if !f.0 || f.2 {
                                f.1 = false;
                            } else {
                                f.1 = simple_preproc_cond(arg, &defined_macros, &seq_int_defines)
                                    .unwrap_or(true);
                                f.2 = f.1;
                            }
                        }
                    }
                    "else" => {
                        if let Some(f) = cond_frames.last_mut() {
                            f.1 = f.0 && !f.2;
                            f.2 = true;
                        }
                    }
                    "endif" => {
                        cond_frames.pop();
                    }
                    "define" => {
                        if !inactive_branch {
                            let name = arg
                                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                                .next()
                                .unwrap_or("");
                            if !name.is_empty() {
                                defined_macros.insert(name.to_string());
                                // Track the int value sequentially for
                                // later `#if NAME` activity: function-
                                // like defines (`NAME(` with no space)
                                // and non-int bodies carry no int value.
                                let rest = arg[name.len()..].trim_start();
                                let function_like = arg.as_bytes().get(name.len()) == Some(&b'(');
                                let value = if function_like {
                                    None
                                } else {
                                    let expr = rest.split("//").next().unwrap_or(rest).trim();
                                    // Signed map directly (see the
                                    // LightingV1 scan twin): chained
                                    // negatives keep their sign.
                                    eval_int_expr(expr, &seq_int_defines)
                                };
                                match value {
                                    Some(v) => {
                                        seq_int_defines.insert(name.to_string(), v);
                                    }
                                    None => {
                                        seq_int_defines.remove(name);
                                    }
                                }
                            }
                        }
                    }
                    "undef" => {
                        if !inactive_branch {
                            let name = arg
                                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                                .next()
                                .unwrap_or("");
                            if !name.is_empty() {
                                defined_macros.remove(name);
                                seq_int_defines.remove(name);
                            }
                        }
                    }
                    _ => {}
                }
                inactive_branch = cond_frames.iter().any(|f| !f.1);
            }
            if directive_rest(t, "version").is_some()
                || t == "#define attribute in"
                || t == "#define varying out"
                || t == "#define varying in"
            {
                continue;
            }
            if !stage_needed_define_names.is_empty() {
                // Masked line: a block-comment-led `#define`
                // (`/*c*/ #define N …`) read `/*c*/` as the first token
                // on the raw line and was never stripped (duplicate
                // macro with the re-emitted folded copy), and a
                // `#define` inside a multi-line block comment stripped
                // as if it were code.
                if let Some(rest) = directive_rest(masked_t, "define") {
                    if rest.starts_with(char::is_whitespace) {
                        let name = rest
                            .trim_start()
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .trim_end_matches(|c: char| {
                                c == '(' || !c.is_ascii_alphanumeric() && c != '_'
                            });
                        // Function-like spellings carry the name before any `(`.
                        let name = name.split('(').next().unwrap_or(name);
                        if stage_needed_define_names.contains(name) {
                            continue;
                        }
                    }
                }
            }
            // Global `const int` lengths re-emitted ahead of the UBO
            // (see the per-stage needed consts): strip those declarators
            // from their original declaration so the emitted copy is the
            // only definition. Function-local shadows (brace depth >
            // 0 at the line) and unneeded grouped declarators stay.
            // Branch-varying names are in no stage's needed set, so
            // their conditional originals stay in place entirely.
            // Wrapped declarations were joined onto one logical line
            // above and mid-line declarations are split into segment
            // chunks by the midline split below, so this head parse
            // sees every collected declarator exactly once.
            if !stage_needed_names.is_empty() && depth_before[logical_start] == 0 {
                // `static` before or after `const` strips its twin too
                // (same head parser as the collector). Head-parse the
                // comment-masked line: a leading block comment
                // (`/* note */ const int N = 4;`) hid the declaration.
                let const_int_rest = const_int_decl_rest(masked_t)
                    .map(|rest| rest.trim().trim_end_matches(';').trim());
                if let Some(rest) = const_int_rest {
                    // The declaration ends at its first `;`: anything
                    // after it on the same line is following code
                    // (`const int N = 4; float g_Init = 1.0;`) that
                    // stripping the declarators must preserve, not
                    // discard with the line.
                    let (decls, tail) = match rest.find(';') {
                        Some(idx) => (rest[..idx].trim(), rest[idx + 1..].trim()),
                        None => (rest, ""),
                    };
                    let declarators = split_top_level_commas(decls);
                    let is_needed = |d: &str| {
                        let name = d.split('=').next().unwrap_or("").trim();
                        stage_needed_names.contains(name)
                    };
                    if declarators.iter().any(|d| is_needed(d)) {
                        let remaining: Vec<&str> = declarators
                            .iter()
                            .copied()
                            .filter(|d| !is_needed(d))
                            .collect();
                        if !remaining.is_empty() {
                            let remaining: Vec<String> =
                                remaining.iter().map(|d| d.trim().to_string()).collect();
                            out.push_str(&format!("const int {};\n", remaining.join(", ")));
                        }
                        if !tail.is_empty() {
                            // The line's trailing `;` was trimmed above;
                            // restore the terminator for the preserved
                            // remainder statement(s).
                            out.push_str(&format!("{tail};\n"));
                        }
                        continue;
                    }
                }
            }
            if decl_keyword_rest(t, "out").is_some_and(|rest| {
                let toks: Vec<&str> = rest.split_whitespace().collect();
                toks.len() == 2
                    && toks[0] == "vec4"
                    && toks[1].trim_end_matches(';') == "out_FragColor"
            }) {
                out.push_str("layout(location = 0) out vec4 out_FragColor;\n");
                continue;
            }
            // Same-line statement split (regardless of any uniform on
            // the line): `float g; varying vec4 v_X;` — the
            // attribute/varying branches below match only at line
            // start, so a declaration after a `;` leaked its keyword
            // verbatim. Split at `;` AND `}` boundaries segment-wise
            // and requeue each chunk as its own logical line (like the
            // uniform/attribute remainders) so every chunk re-enters
            // the converting branches in order: an attribute between
            // two `}`s (`void m(){} attribute vec4 a_P; void main(){}`)
            // sits in the segment after the FIRST `}`, which a
            // `;`-only split never isolated. Only a brace-balanced
            // prefix splits: a `varying` inside a function body is not
            // a global declaration and must not be lifted out of it.
            // Detection runs on the comment/string-masked line
            // (`masked_line`, byte offsets matching `line`): a raw scan
            // missed block-comment-led declarations (`/*c*/ varying …`
            // read `/*c*/` as the first token) and treated a commented
            // declaration after a `;` inside a block comment as a real
            // midline declaration (phantom conversion).
            let midline_decl = {
                let mut found = false;
                let mut seg_start = 0usize;
                for seg in masked_line.split([';', '}']) {
                    if seg_start > 0 {
                        let prefix = &masked_line[..seg_start];
                        if prefix.matches('{').count() == prefix.matches('}').count() {
                            let mut rest = seg.trim();
                            // Qualifiers and `layout(…)` interleave
                            // mid-line (`; layout(location = 0) varying
                            // …`, `; flat layout(…) in …`): alternate
                            // both skips in one loop, or the segment
                            // head reads `layout` and never splits.
                            loop {
                                let after_layout = skip_layout_prefix(rest);
                                if after_layout.len() < rest.trim_start().len() {
                                    rest = after_layout;
                                    continue;
                                }
                                let first = rest.split_whitespace().next().unwrap_or("");
                                if matches!(
                                    first,
                                    "highp"
                                        | "mediump"
                                        | "lowp"
                                        | "flat"
                                        | "smooth"
                                        | "centroid"
                                        | "noperspective"
                                        | "sample"
                                        | "invariant"
                                ) && rest.len() > first.len()
                                {
                                    rest = rest[first.len()..].trim_start();
                                } else {
                                    break;
                                }
                            }
                            let first = rest.split_whitespace().next().unwrap_or("");
                            // `const`/`static` starters split too: a
                            // mid-line global `const int` after a `;`/`}`
                            // (`float g; const int N = 4;`) must reach the
                            // needed-const stripper as its own chunk —
                            // the line-start head parse never saw it and
                            // the re-emitted copy duplicated the original.
                            // The brace-balance prefix test above keeps
                            // function-local consts unsplit.
                            let is_start = first == "attribute"
                                || first == "varying"
                                || first == "const"
                                || first == "static"
                                || (is_vert && (first == "in" || first == "out"))
                                || (!is_vert && first == "in");
                            if is_start && rest.split_whitespace().count() >= 2 {
                                found = true;
                                break;
                            }
                        }
                    }
                    seg_start += seg.len() + 1;
                }
                found
            };
            if midline_decl {
                // Requeue split at BOTH `;` and `}` boundaries: a
                // `;`-only split kept `void m(){} attribute …` in one
                // chunk whose line-start branches still miss it.
                // Boundaries come from the masked line (separators
                // inside comments/strings are blanked there, so chunks
                // never split inside a block comment) and slice the
                // original line at the same byte offsets. The first
                // chunk carries this line's block-comment start state;
                // later chunks start right after a code separator.
                let mut chunk_start = 0usize;
                for (i, c) in masked_line.char_indices() {
                    if c == ';' || c == '}' {
                        pending_lines.push_back((
                            line[chunk_start..=i].to_string(),
                            logical_start,
                            false,
                            chunk_start == 0 && chunk_starts_in_block,
                        ));
                        chunk_start = i + c.len_utf8();
                    }
                }
                if chunk_start < line.len() {
                    pending_lines.push_back((
                        line[chunk_start..].to_string(),
                        logical_start,
                        false,
                        chunk_start == 0 && chunk_starts_in_block,
                    ));
                }
                continue;
            }
            // Precision qualifiers may precede the `attribute` keyword
            // (`highp attribute vec4 …`): skip them before the keyword
            // check, or the declaration leaks `attribute` into GLSL 450.
            // Recognition runs on the block-comment-masked line
            // (`masked_t`): an `attribute`/`in` inside a `/* … */`
            // span must not convert, and one after a same-line block
            // comment must.
            let attr_input = {
                let mut r = masked_t;
                loop {
                    // A balanced `layout(…)` prefix may lead the
                    // declaration (`layout(location = 0) in vec4 …`):
                    // skip it before the keyword check, or the attribute
                    // leaks verbatim with no location (and the reflection
                    // in `attribute_declarations` advances locations the
                    // rewrite never assigned).
                    let after_layout = skip_layout_prefix(r);
                    if after_layout.len() < r.trim_start().len() {
                        r = after_layout;
                        continue;
                    }
                    let first = r.split_whitespace().next().unwrap_or("");
                    // Interpolation qualifiers may precede the keyword
                    // too (`flat in vec3 …` is a vertex attribute):
                    // stripping precision only let those fall through
                    // to the varying filter (vertex `in` excluded)
                    // and leak without a location.
                    if matches!(
                        first,
                        "highp"
                            | "mediump"
                            | "lowp"
                            | "flat"
                            | "smooth"
                            | "centroid"
                            | "noperspective"
                            | "sample"
                            | "invariant"
                    ) && r.len() > first.len()
                    {
                        r = r[first.len()..].trim_start();
                    } else {
                        break;
                    }
                }
                r
            };
            // Modern vertex `in` declarations are attributes: treat
            // them like the `attribute` keyword (layout location in)
            // instead of leaking verbatim with no location (the
            // fragment `in` case is the varying branch below).
            // `layout(…)` may also sit after the keyword (`in layout(…)
            // vec4 …`): skip it on this side too, so the emitted
            // declaration carries exactly one layout qualifier (the
            // freshly assigned location) and the type-token read below
            // sees the real type for the location advance.
            let attr_rest = decl_keyword_rest(attr_input, "attribute")
                .or_else(|| {
                    if is_vert {
                        decl_keyword_rest(attr_input, "in")
                    } else {
                        None
                    }
                })
                .map(skip_layout_prefix);
            if let Some(rest) = attr_rest {
                // Split at the declaration's `;`: anything after it on
                // the line re-enters the loop as its own logical line
                // (the old verbatim leak kept a following `attribute`/
                // statement inside this layout line unconverted).
                let (decl_rest, remainder) = match rest.find(';') {
                    Some(p) => (&rest[..=p], rest[p + 1..].trim_start()),
                    None => (rest, ""),
                };
                // A declaration broken by an intervening directive (no
                // `;` yet) ends in a declarator comma: emit it terminated
                // (the resumed declarators get their own layout line).
                let decl_rest_clean = decl_rest
                    .trim_end()
                    .trim_end_matches(';')
                    .trim_end()
                    .trim_end_matches(',');
                // Directive-broken segment with NO declarator yet
                // (`attribute vec4` before a `#…` line, the declarator
                // resuming after it): hold it — do not emit a
                // location-without-declarator line (`… in vec4;` is
                // invalid GLSL) and do not advance the location. The
                // `join_resume` prefix re-emits the type when the
                // resumed declarator line converts.
                let has_declarator = {
                    let mut r = decl_rest_clean;
                    loop {
                        let after_layout = skip_layout_prefix(r);
                        if after_layout.len() < r.trim_start().len() {
                            r = after_layout;
                            continue;
                        }
                        let first = r.split_whitespace().next().unwrap_or("");
                        if matches!(
                            first,
                            "highp"
                                | "mediump"
                                | "lowp"
                                | "flat"
                                | "smooth"
                                | "centroid"
                                | "noperspective"
                                | "sample"
                                | "invariant"
                        ) && r.len() > first.len()
                        {
                            r = r[first.len()..].trim_start();
                            continue;
                        }
                        break;
                    }
                    let mut toks = r.splitn(2, char::is_whitespace);
                    let _ty = toks.next().unwrap_or("");
                    toks.next()
                        .is_some_and(|rest| !rest.trim().trim_start_matches('*').trim().is_empty())
                };
                if !has_declarator && !decl_rest.contains(';') {
                    continue;
                }
                out.push_str(&format!(
                    "layout(location = {attr_loc}) in {decl_rest_clean};\n"
                ));
                // An array attribute occupies one location per element and a
                // matrix attribute one per column, so the next attribute's
                // location advances by array length × matrix columns summed
                // over every declarator — a flat `+= 1` aliased the following
                // attribute onto a matrix/array element's slot.
                let mut attr_rest = decl_rest;
                loop {
                    let after_layout = skip_layout_prefix(attr_rest);
                    if after_layout.len() < attr_rest.trim_start().len() {
                        attr_rest = after_layout;
                        continue;
                    }
                    let first = attr_rest.split_whitespace().next().unwrap_or("");
                    if matches!(
                        first,
                        "highp"
                            | "mediump"
                            | "lowp"
                            | "flat"
                            | "smooth"
                            | "centroid"
                            | "noperspective"
                            | "sample"
                            | "invariant"
                    ) && attr_rest.len() > first.len()
                    {
                        attr_rest = attr_rest[first.len()..].trim_start();
                    } else {
                        break;
                    }
                }
                let mut parts = attr_rest.splitn(2, char::is_whitespace);
                let ty = parts.next().unwrap_or("");
                let cols = matrix_columns(ty);
                let declarators = parts.next().unwrap_or("").trim_end_matches(';');
                let mut slots: u32 = 0;
                for segment in split_top_level_commas(declarators) {
                    // Empty trailing segment at a directive break (the
                    // declarator list ends in a comma): no slot —
                    // resumed declarators stay dense (mirrors the
                    // varying branch and `attribute_declarations`).
                    if segment.trim().is_empty() {
                        continue;
                    }
                    // Full multi-dimensional element count: an
                    // `a[2][3]` attribute occupies 6 locations.
                    let len = bracket_total_count_u32(segment, stage_int_defines).max(1);
                    slots = slots.saturating_add(len.saturating_mul(cols));
                }
                match attr_loc.checked_add(slots.max(1)) {
                    Some(v) => attr_loc = v,
                    None => {
                        location_overflow = true;
                        attr_loc = u32::MAX;
                    }
                }
                if !remainder.is_empty() {
                    pending_lines.push_back((remainder.to_string(), logical_start, false, false));
                }
                continue;
            }
            // Detect `main` robustly: same-line after preceding code
            // (`void m() {} void main() {`), extra whitespace
            // (`void  main ()`), or split across lines (`void\nmain`,
            // `void main\n()`, `void main(\n) {`). The injection point
            // is the `{` opening main's body (searched after the
            // `main(` match, never an earlier function's brace).
            let main_head_end_at = main_head_end(masked_t);
            let is_main_start = main_head_end_at.is_some()
                || (ends_with_word(masked_t, "main")
                    && ends_with_word(masked_t.trim_end_matches("main").trim_end(), "void"))
                || (main_void_pending
                    && masked_t.strip_prefix("main").is_some_and(|rest| {
                        rest.chars()
                            .next()
                            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                    }));
            if main_void_pending && !is_main_start {
                main_void_pending = false;
            }
            if ends_with_word(masked_t, "void") {
                main_void_pending = true;
            }
            if main_pending && (in_main_signature || is_main_start) {
                // A same-line prefix of completed statements before
                // `main` (`uniform float g_X[2]; void main() {`,
                // `varying …; void main() {`) must go through the
                // declaration branches first: emitting the whole
                // line verbatim injected the array-init after an
                // unconverted (duplicate/leaked) declaration.
                // Requeue the prefix ahead of the `main` remainder;
                // the remainder has no prefix, so injection fires
                // on it next round with `main_pending` still set.
                if let Some((head_start, _)) = main_head_bounds(&masked_line) {
                    let prefix = &line[..head_start];
                    if masked_line[..head_start].contains(';') {
                        // The remainder is NOT queued behind the
                        // prefix: the prefix's own requeued chunks
                        // (a varying after a uniform) would land
                        // behind it and convert after `main` again.
                        // It waits in `deferred_main`, taken only
                        // once the pending queue has drained.
                        deferred_main = Some((line[head_start..].to_string(), logical_start));
                        pending_lines.push_back((
                            prefix.to_string(),
                            logical_start,
                            false,
                            chunk_starts_in_block,
                        ));
                        continue;
                    }
                }
                in_main_signature = true;
                main_void_pending = false;
                let brace_at = match main_head_end(&masked_line) {
                    Some(end) => masked_line[end..]
                        .find('{')
                        .map(|off| end + off)
                        .filter(|&b| !masked_line[end..b].contains(';')),
                    None => masked_line.find('{'),
                };
                if let Some(brace) = brace_at {
                    out.push_str(&line[..=brace]);
                    out.push('\n');
                    out.push_str(&array_init);
                    out.push_str(&line[brace + 1..]);
                    out.push('\n');
                    main_pending = false;
                    in_main_signature = false;
                    continue;
                }
            }
            // Via the shared `parse_varying_decl` so precision-qualified
            // spellings (`highp varying vec4 …`, `varying highp vec4 …`)
            // convert to `layout(location) in/out` exactly like the plain
            // form — previously they fell through verbatim (no location),
            // so the two stages keyed the varying inconsistently (and
            // `varying` is not valid GLSL 450 at all). Stage-appropriate
            // kinds only: vertex `varying`/`out`, fragment `varying`/`in`
            // (a vertex `in` is an attribute input, handled above).
            // `parse_varying_decl` covers vec2/3/4 (the location-keyed
            // linking case); scalar/other varyings (`varying float …`)
            // fall back to the generic token split so they still convert
            // instead of leaking `varying` into GLSL 450.
            // Masked recognition (see `attr_input` above): parse the
            // block-comment-masked line, not the raw trimmed line.
            let varying_decl: Option<(String, &str)> = parse_varying_decl(masked_t)
                .filter(|decl| {
                    if is_vert {
                        matches!(decl.0, "varying" | "out")
                    } else {
                        matches!(decl.0, "varying" | "in")
                    }
                })
                .map(|(_, width, rest)| {
                    // The type token sits after any precision/storage
                    // qualifiers (parse_varying_decl consumed them but
                    // does not return the type spelling). A leading or
                    // interspersed `layout(…)` must be skipped too, or
                    // its token is re-extracted as the type.
                    let layout_free = strip_layout_parens(masked_t);
                    let ty = layout_free
                        .split_whitespace()
                        .find(|tok| {
                            !matches!(
                                *tok,
                                "highp"
                                    | "mediump"
                                    | "lowp"
                                    | "flat"
                                    | "smooth"
                                    | "centroid"
                                    | "noperspective"
                                    | "sample"
                                    | "invariant"
                                    | "varying"
                                    | "in"
                                    | "out"
                            )
                        })
                        .unwrap_or(match width {
                            2 => "vec2",
                            3 => "vec3",
                            _ => "vec4",
                        });
                    (ty.to_string(), rest)
                })
                .or_else(|| {
                    // Generic fallback (non-vec varyings: scalar/matrix
                    // `in`/`out`/`varying`), precision-aware in either
                    // position. The stage keyword converts here too
                    // (vertex `out`, fragment `in`): a scalar/mat
                    // varying spelled with its stage keyword previously
                    // kept its verbatim form with NO location, so the
                    // two stages linked it inconsistently (or not at
                    // all) while vec spellings got locations above.
                    let base = {
                        // Precision/interpolation qualifiers may precede the
                        // `varying` keyword (`flat varying …`, `smooth highp
                        // varying …`): strip the whole leading run, not just
                        // one precision token.
                        let mut base = masked_t;
                        loop {
                            // `layout(…)` may lead the declaration or sit
                            // between qualifiers: skip it so the type token
                            // below is the real type, not `layout`.
                            let after_layout = skip_layout_prefix(base);
                            if after_layout.len() < base.trim_start().len() {
                                base = after_layout;
                                continue;
                            }
                            let first = base.split_whitespace().next().unwrap_or("");
                            if matches!(
                                first,
                                "highp"
                                    | "mediump"
                                    | "lowp"
                                    | "flat"
                                    | "smooth"
                                    | "centroid"
                                    | "noperspective"
                                    | "sample"
                                    | "invariant"
                            ) && base.len() > first.len()
                            {
                                base = base[first.len()..].trim_start();
                            } else {
                                break;
                            }
                        }
                        base
                    };
                    let stage_kw = if is_vert { "out" } else { "in" };
                    decl_keyword_rest(base, "varying")
                        .or_else(|| decl_keyword_rest(base, stage_kw))
                        .and_then(|mut rest| {
                            loop {
                                let after_layout = skip_layout_prefix(rest);
                                if after_layout.len() < rest.trim_start().len() {
                                    rest = after_layout;
                                    continue;
                                }
                                let first = rest.split_whitespace().next()?;
                                if matches!(
                                    first,
                                    "highp"
                                        | "mediump"
                                        | "lowp"
                                        | "flat"
                                        | "smooth"
                                        | "centroid"
                                        | "noperspective"
                                        | "sample"
                                        | "invariant"
                                ) && rest.len() > first.len()
                                {
                                    rest = rest[first.len()..].trim_start();
                                } else {
                                    break;
                                }
                            }
                            let mut parts = rest.splitn(2, char::is_whitespace);
                            let ty = parts.next()?;
                            let names = parts.next()?;
                            Some((ty.to_string(), names))
                        })
                });
            if let Some((ty_owned, rest)) = varying_decl {
                if inactive_branch {
                    // Inactive `#if` branch: emit verbatim (the
                    // downstream preprocessor removes the region) and
                    // allocate NO location, so shared varyings after
                    // the branch keep their vertex-stage locations.
                    out.push_str(line);
                    out.push('\n');
                    continue;
                }
                let ty = ty_owned.as_str();
                let decl = rest.split(';').next().unwrap_or(rest).trim();
                let qualifier = if is_vert { "out" } else { "in" };
                // Preserve interpolation qualifiers (`flat`/`centroid`/
                // `noperspective`/`sample`, before or after the storage
                // keyword) instead of dropping them: a `flat` varying
                // re-emitted as a plain `in`/`out` silently switches to
                // smooth interpolation. `smooth` is the GLSL default and
                // stays implicit; precision qualifiers are dropped.
                let interp_prefix: String = {
                    let mut seen: Vec<&str> = Vec::new();
                    // Skip `layout(…)` first (like the linked-fix site):
                    // `layout(location = 0) flat in …` broke the scan
                    // at the layout token and dropped the `flat`.
                    let layout_stripped = strip_layout_parens(masked_t);
                    for tok in layout_stripped.split_whitespace() {
                        let tok = tok.trim_end_matches(';');
                        if matches!(tok, "flat" | "centroid" | "noperspective" | "sample") {
                            if !seen.contains(&tok) {
                                seen.push(tok);
                            }
                        } else if matches!(
                            tok,
                            "highp"
                                | "mediump"
                                | "lowp"
                                | "smooth"
                                | "invariant"
                                | "varying"
                                | "in"
                                | "out"
                        ) {
                            continue;
                        } else {
                            break;
                        }
                    }
                    if seen.is_empty() {
                        String::new()
                    } else {
                        format!("{} ", seen.join(" "))
                    }
                };
                // One layout line per declarator (grouped `varying vec2 a, b;` works too),
                // keyed by the base name so `v_X[4]` in one stage links with `v_X` (or
                // `v_X[4]`) in the other. `varying vec2 v_TexCoord[4];` occupies one
                // location per element.
                let names = decl;
                {
                    for segment in split_top_level_commas(names) {
                        let segment = segment.trim();
                        if segment.is_empty() {
                            continue;
                        }
                        let base = segment.split('[').next().unwrap_or(segment).trim();
                        // One location per array element (full
                        // multi-dimensional product), times one per
                        // matrix column: a `mat4` varying occupies
                        // four locations.
                        let slots = bracket_total_count_u32(segment, stage_int_defines)
                            .max(1)
                            .saturating_mul(matrix_columns(ty));
                        let loc = *varying_locs.entry(base.to_string()).or_insert_with(|| {
                            let l = *next_loc;
                            match next_loc.checked_add(slots) {
                                Some(v) => *next_loc = v,
                                None => {
                                    location_overflow = true;
                                    *next_loc = u32::MAX;
                                }
                            }
                            l
                        });
                        out.push_str(&format!(
                            "layout(location = {loc}) {interp_prefix}{qualifier} {ty} {segment};\n"
                        ));
                    }
                }
                // Preserve the same-line remainder (a second varying,
                // `void main() {…}`, …) as its own logical line: the
                // old first-`;` truncation discarded it entirely.
                if let Some(p) = masked_t.find(';') {
                    let remainder = masked_t[p + 1..].trim();
                    if !remainder.is_empty() {
                        pending_lines.push_back((
                            remainder.to_string(),
                            logical_start,
                            false,
                            false,
                        ));
                    }
                }
                continue;
            }
            // Mid-line uniforms count too (`float g_X; uniform …` after
            // a same-line global): detection is per statement segment,
            // not only at line start.
            let uniform_somewhere = masked_t
                .split([';', '{', '}'])
                .any(|seg| uniform_decl_rest(seg.trim()).is_some());
            if uniform_somewhere && !from_uniform_requeue {
                // Split at statement boundaries: several statements can
                // share the line (`uniform float g_A; void main() {}`),
                // and dropping the whole line for its uniform statement
                // discarded the following code. Uniform chunks are
                // dropped/split as before; every other chunk is
                // requeued as its own logical line (like the
                // attribute/varying remainders) so a same-line
                // `varying`/`attribute` converts instead of leaking
                // verbatim into the 450 output.
                // Chunk boundaries are `;` AND `}` (a uniform after a
                // same-line `}` was missed by the `;`-only split),
                // taken from the masked line so separators inside
                // comments/strings do not split; masked byte offsets
                // match `line`, so each chunk pairs its original text
                // (requeued/emitted verbatim) with its masked twin
                // (recognition).
                let mut chunk_ranges: Vec<(usize, usize)> = Vec::new();
                {
                    let mut chunk_start = 0usize;
                    for (idx, c) in masked_line.char_indices() {
                        if c == ';' || c == '}' {
                            chunk_ranges.push((chunk_start, idx + c.len_utf8()));
                            chunk_start = idx + c.len_utf8();
                        }
                    }
                    if chunk_start < masked_line.len() {
                        chunk_ranges.push((chunk_start, masked_line.len()));
                    }
                }
                for &(chunk_start, chunk_end) in &chunk_ranges {
                    let chunk = &line[chunk_start..chunk_end];
                    let ct = masked_line[chunk_start..chunk_end].trim();
                    if uniform_decl_rest(ct).is_none() {
                        // Requeue EVERY non-uniform chunk in line
                        // order: emitting a following chunk (above
                        // all `void main() {…}`) verbatim in place
                        // put it in the output before a requeued
                        // `varying`/`attribute` chunk from the same
                        // line was converted — use before declaration.
                        // Declaration-start chunks re-enter the
                        // converting branches; other chunks carry
                        // the skip flag so a chunk like
                        // `void main() { uniform …;` cannot loop
                        // back into this branch without progress
                        // (it emits verbatim on re-entry, and the
                        // main-injection check above still runs).
                        let mut decl_start = ct;
                        loop {
                            let first = decl_start.split_whitespace().next().unwrap_or("");
                            if matches!(
                                first,
                                "highp"
                                    | "mediump"
                                    | "lowp"
                                    | "flat"
                                    | "smooth"
                                    | "centroid"
                                    | "noperspective"
                                    | "sample"
                                    | "invariant"
                            ) && decl_start.len() > first.len()
                            {
                                decl_start = decl_start[first.len()..].trim_start();
                            } else {
                                break;
                            }
                        }
                        let first = decl_start.split_whitespace().next().unwrap_or("");
                        let converts = matches!(first, "varying" | "in" | "out" | "attribute");
                        pending_lines.push_back((
                            chunk.to_string(),
                            logical_start,
                            !converts,
                            chunk_start == 0 && chunk_starts_in_block,
                        ));
                        continue;
                    }
                    if let Some((sampler_ty, declared)) = uniform_sampler_declarators(ct) {
                        // `naga::front::glsl` has no combined `sampler2D` uniform type, so each WE
                        // sampler is split into a `texture2D` at (set 1, binding N) and a `sampler`
                        // at (set 1, binding N + 8); a macro re-combines them at every use site.
                        // Grouped declarators emit one pair per name, and the slot is matched on
                        // the exact name (`g_Texture10` must not alias slot 1 via substring).
                        // The declarator list comes from the shared whitespace-flexible parser
                        // (`sampler2d_declarator_names`), so a tab-aligned declaration emits at
                        // exactly the slot the extra-slot allocation and reflect pass compute.
                        // An array declaration (`sampler2D g_Texture0[2]`) is emitted under its
                        // base name only: the base slot carries element 0's binding
                        // (per-element bindings for indexed uses are not modelled), so a bare
                        // `g_Texture0` samples element 0 and `g_Texture0[0]` still expands
                        // through the macro. Reflection strips `[..]` the same way.
                        let mut emitted_samplers: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        for name in declared {
                            if !emitted_samplers.insert(name.clone()) {
                                continue;
                            }
                            let name = name.as_str();
                            let slot = (0..8)
                                .find(|s| name == format!("g_Texture{s}"))
                                .map(|s| s as u32)
                                .or_else(|| extra_sampler_slots.get(name).copied())
                                // Unreachable for a name the pre-scan accepted; stay off slot 0.
                                .unwrap_or(WE_EXTRA_TEXTURE_BINDING_BASE);
                            // The separated texture type follows the sampler family
                            // (`samplerCube` -> `textureCube`, `isampler2D` ->
                            // `itexture2D`, shadow variants keep their suffix); the
                            // macro still recombines under the original type name.
                            let texture_ty = separated_texture_type(&sampler_ty)
                                .unwrap_or_else(|| "texture2D".to_string());
                            out.push_str(&format!(
                            "layout(set = 1, binding = {slot}) uniform {texture_ty} {name}{WE_TEXTURE_SUFFIX};\n\
                             layout(set = 1, binding = {}) uniform sampler {name}{WE_SAMPLER_SUFFIX};\n\
                             #define {name} {sampler_ty}({name}{WE_TEXTURE_SUFFIX}, {name}{WE_SAMPLER_SUFFIX})\n",
                            slot + WE_SAMPLER_BINDING_OFFSET,
                        ));
                        }
                    } else if uniform_decl_rest(ct)
                        .and_then(|rest| rest.split_whitespace().next())
                        .is_some_and(|ty| {
                            ty.starts_with("image")
                                || ty.starts_with("iimage")
                                || ty.starts_with("uimage")
                        })
                    {
                        // Storage-image uniforms have no separated split and no
                        // UBO home: keep the declaration verbatim (GLSL 450 form)
                        // instead of dropping it with the UBO uniforms.
                        out.push_str(chunk);
                    }
                }
                out.push('\n');
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        if location_overflow || sizing_overflow {
            // Overflowed location/size arithmetic (huge crafted array
            // dimensions): fail the shader as a parse error via the
            // preprocessor instead of emitting wrapped locations.
            out.push_str("#error \"shader location/size overflow\"\n");
        }
        out
    };

    let v450 = rewrite_stage(
        vert_src,
        true,
        &mut varying_locations,
        &mut next_varying_loc,
        &vert_needed_consts,
        &vert_needed_names,
        &vert_needed_defines,
        &vert_needed_define_names,
        &vert_int_defines,
    );
    let f450 = rewrite_stage(
        frag_src,
        false,
        &mut varying_locations,
        &mut next_varying_loc,
        &frag_needed_consts,
        &frag_needed_names,
        &frag_needed_defines,
        &frag_needed_define_names,
        &frag_int_defines,
    );
    (v450, f450, uniform_fields, total_ubo_size)
}

/// Text inside every `[...]` group of a declarator, in order
/// (`a[2][3]` → `["2", "3"]`; trimming every trailing `]` turned the
/// multi-dimensional length into the unparseable `2][3`).
fn bracket_inners(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        // Matching `]` for this `[` (nested brackets inside an
        // expression stay part of the dimension text).
        let mut depth = 1i32;
        let mut close = None;
        for (i, ch) in after.char_indices() {
            match ch {
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close) = close else { break };
        out.push(after[..close].trim());
        rest = &after[close + 1..];
    }
    out
}

/// One bracket dimension folded through the collected `#define`s
/// (unresolvable dimensions count as 1, as before).
fn bracket_dim_count(inner: &str, int_defines: &HashMap<String, usize>) -> usize {
    // Leading-zero dimensions are octal (`[010]` is 8 elements, not 10):
    // the decimal parse must not win over the base-8 reading.
    let inner = inner.trim();
    let octal = (inner.len() > 1 && inner.starts_with('0'))
        .then(|| usize::from_str_radix(inner, 8).ok())
        .flatten();
    octal
        .or_else(|| inner.parse::<usize>().ok())
        .or_else(|| {
            eval_int_expr_usize_map(inner, int_defines).and_then(|v| usize::try_from(v).ok())
        })
        .unwrap_or(1)
}

/// Total element count of a (possibly multi-dimensional) array
/// declarator: the product of every bracket dimension, folded
/// through the collected `#define`s. A non-array declarator counts 1.
fn bracket_array_count(raw_name: &str, int_defines: &HashMap<String, usize>) -> usize {
    bracket_inners(raw_name).iter().fold(1usize, |acc, inner| {
        acc.saturating_mul(bracket_dim_count(inner, int_defines))
    })
}

/// [`bracket_array_count`] clamped into the `u32` location space.
fn bracket_total_count_u32(raw_name: &str, int_defines: &HashMap<String, usize>) -> u32 {
    u32::try_from(bracket_array_count(raw_name, int_defines)).unwrap_or(u32::MAX)
}

fn std140_align_and_size(
    glsl_type: &str,
    raw_name: &str,
    int_defines: &HashMap<String, usize>,
) -> (usize, usize) {
    if raw_name.contains('[') {
        let count = bracket_array_count(raw_name, int_defines);
        // std140 array stride: the element size rounded up to a 16-byte multiple
        // (scalar/vec2/vec3 elements stride 16, mat3 strides its 48-byte size,
        // mat4 64) — not a flat 16*count for every element type.
        let (_, elem_size) = std140_scalar_align_and_size(glsl_type);
        let stride = elem_size.div_ceil(16) * 16;
        // Saturating: a crafted huge dimension saturates to the
        // `usize::MAX` sentinel the sizing loop turns into a shader
        // parse error, instead of panicking/wrapping here.
        return (16, stride.checked_mul(count).unwrap_or(usize::MAX));
    }
    std140_scalar_align_and_size(glsl_type)
}

pub(crate) fn std140_scalar_align_and_size(glsl_type: &str) -> (usize, usize) {
    // Matrix spellings (`mat2x4`, HLSL `float4x2`, …) size from their
    // spelling: `cols` columns of `rows`-component vectors, each
    // column padded to a 16-byte std140 stride. Unlisted non-square
    // matrices must not fall through to the (16, 16) default.
    if let Some(size) = std140_matrix_size(glsl_type) {
        return (16, size);
    }
    match glsl_type {
        "float" | "int" | "uint" | "bool" | "float1" | "int1" | "uint1" | "bool1" => (4, 4),
        "vec2" | "ivec2" | "uvec2" | "bvec2" | "float2" | "int2" | "uint2" | "bool2" => (8, 8),
        "vec3" | "ivec3" | "uvec3" | "bvec3" | "float3" | "int3" | "uint3" | "bool3" => (16, 12),
        "vec4" | "ivec4" | "uvec4" | "bvec4" | "float4" | "int4" | "uint4" | "bool4" => (16, 16),
        _ => (16, 16),
    }
}

/// std140 byte size of a matrix type spelling (`matCxR`/`matC` squares
/// and the HLSL `floatCxR`/`intCxR`/`uintCxR`/`boolCxR` forms):
/// `cols * round_up(rows * 4, 16)`.
fn std140_matrix_size(glsl_type: &str) -> Option<usize> {
    let (cols, rows) = parse_matrix_dims(glsl_type)?;
    let stride = (rows * 4).div_ceil(16) * 16;
    Some(cols * stride)
}

/// `(columns, rows)` of a matrix type spelling, following the
/// `matrix_columns` convention (first number is the column count):
/// `mat2x4` → (2, 4), `mat3` → (3, 3), `float4x2` → (4, 2).
pub(crate) fn parse_matrix_dims(glsl_type: &str) -> Option<(usize, usize)> {
    let ty = glsl_type.trim();
    let dims = |rest: &str| -> Option<(usize, usize)> {
        if let Some((c, r)) = rest.split_once('x') {
            let cols: usize = c.parse().ok()?;
            let rows: usize = r.parse().ok()?;
            if (1..=4).contains(&cols) && (1..=4).contains(&rows) {
                return Some((cols, rows));
            }
            return None;
        }
        let n: usize = rest.parse().ok()?;
        ((1..=4).contains(&n)).then_some((n, n))
    };
    for mat_prefix in ["mat", "imat", "umat", "bmat"] {
        if let Some(rest) = ty.strip_prefix(mat_prefix) {
            return dims(rest);
        }
    }
    for prefix in ["float", "int", "uint", "bool"] {
        if let Some(rest) = ty.strip_prefix(prefix) {
            if rest.contains('x') {
                return dims(rest);
            }
        }
    }
    None
}

/// Maps the HLSL-style aliases from the preamble (`float2` .. `int4`) to their GLSL type names.
fn normalize_glsl_type(ty: &str) -> &str {
    match ty {
        "float1" => "float",
        "int1" => "int",
        "uint1" => "uint",
        "bool1" => "bool",
        "float2" => "vec2",
        "float3" => "vec3",
        "float4" => "vec4",
        "int2" => "ivec2",
        "int3" => "ivec3",
        "int4" => "ivec4",
        "uint2" => "uvec2",
        "uint3" => "uvec3",
        "uint4" => "uvec4",
        "bool2" => "bvec2",
        "bool3" => "bvec3",
        "bool4" => "bvec4",
        // HLSL matrix aliases (`floatCxR`/`intCxR`/`uintCxR`/`boolCxR`)
        // emitted into the UBO (which precedes the preamble's `#define`
        // aliases, so they must already be GLSL spellings): map each to
        // its `matCxR`/`imatCxR`/`umatCxR`/`bmatCxR` form.
        "float1x1" => "mat1x1",
        "float1x2" => "mat1x2",
        "float1x3" => "mat1x3",
        "float1x4" => "mat1x4",
        "float2x1" => "mat2x1",
        "float2x2" => "mat2x2",
        "float2x3" => "mat2x3",
        "float2x4" => "mat2x4",
        "float3x1" => "mat3x1",
        "float3x2" => "mat3x2",
        "float3x3" => "mat3x3",
        "float3x4" => "mat3x4",
        "float4x1" => "mat4x1",
        "float4x2" => "mat4x2",
        "float4x3" => "mat4x3",
        "float4x4" => "mat4x4",
        "int1x1" => "imat1x1",
        "int1x2" => "imat1x2",
        "int1x3" => "imat1x3",
        "int1x4" => "imat1x4",
        "int2x1" => "imat2x1",
        "int2x2" => "imat2x2",
        "int2x3" => "imat2x3",
        "int2x4" => "imat2x4",
        "int3x1" => "imat3x1",
        "int3x2" => "imat3x2",
        "int3x3" => "imat3x3",
        "int3x4" => "imat3x4",
        "int4x1" => "imat4x1",
        "int4x2" => "imat4x2",
        "int4x3" => "imat4x3",
        "int4x4" => "imat4x4",
        "uint1x1" => "umat1x1",
        "uint1x2" => "umat1x2",
        "uint1x3" => "umat1x3",
        "uint1x4" => "umat1x4",
        "uint2x1" => "umat2x1",
        "uint2x2" => "umat2x2",
        "uint2x3" => "umat2x3",
        "uint2x4" => "umat2x4",
        "uint3x1" => "umat3x1",
        "uint3x2" => "umat3x2",
        "uint3x3" => "umat3x3",
        "uint3x4" => "umat3x4",
        "uint4x1" => "umat4x1",
        "uint4x2" => "umat4x2",
        "uint4x3" => "umat4x3",
        "uint4x4" => "umat4x4",
        "bool1x1" => "bmat1x1",
        "bool1x2" => "bmat1x2",
        "bool1x3" => "bmat1x3",
        "bool1x4" => "bmat1x4",
        "bool2x1" => "bmat2x1",
        "bool2x2" => "bmat2x2",
        "bool2x3" => "bmat2x3",
        "bool2x4" => "bmat2x4",
        "bool3x1" => "bmat3x1",
        "bool3x2" => "bmat3x2",
        "bool3x3" => "bmat3x3",
        "bool3x4" => "bmat3x4",
        "bool4x1" => "bmat4x1",
        "bool4x2" => "bmat4x2",
        "bool4x3" => "bmat4x3",
        "bool4x4" => "bmat4x4",
        other => other,
    }
}

/// Public accessor for the exact preamble prepended to every WE shader.
pub fn we_glsl_preamble() -> &'static str {
    WE_GLSL_PREAMBLE
}

/// The `#require LightingV1` replacement stub (rule 3).
pub fn lighting_v1_stub() -> &'static str {
    LIGHTING_V1_STUB
}

/// Metadata carried in the trailing JSON comment of a WE uniform declaration, e.g.
/// `uniform float g_Speed; // {"material":"speed","label":"ui_speed","default":1.0}` or
/// `uniform sampler2D g_Texture1; // {"combo":"MASK","default":"util/white"}`.
#[derive(Debug, Clone, PartialEq)]
pub struct UniformCommentMetadata {
    pub glsl_type: String,
    pub name: String,
    /// `material` key: the material/user-property name this uniform is bound from.
    pub material: Option<String>,
    pub label: Option<String>,
    /// `combo` key (samplers only): combo auto-activated when the slot is bound (Rule 2).
    pub combo: Option<String>,
    /// Raw `default` value (number, `"x y z"` string, texture path, ...).
    pub default: Option<Value>,
    /// The full parsed comment object.
    pub raw: Value,
}

/// The JSON object embedded in a `//` comment, if any: joined wrapped
/// declarations concatenate several physical-line comments with spaces
/// (`plain {"default":1} {"combo":"X"}`), which no longer parses as one
/// JSON value — extracting a balanced `{…}` object (string-aware
/// matching from each candidate `{`) recovers the metadata the
/// execution-side parsers read. Candidates are tried outermost-first:
/// a complete object contained inside another complete object never
/// wins, so a nested object (`{"material":"x","default":{…}}`)
/// returns the outer object instead of the innermost `{…}` the
/// last-`{` scan used to return; among disjoint objects the largest
/// wins, with the last winning an equal-size tie (the joined-comment
/// semantics existing parsers rely on).
fn extract_comment_json_object(comment: &str) -> Option<Value> {
    // Single left-to-right pass: each candidate `{` is matched once;
    // a successfully parsed outermost object is recorded and the
    // cursor jumps past its end, so nested candidates inside it are
    // never tried (outermost-first by construction, no O(c²)
    // containment sweep, no candidate clones). A balanced span that
    // fails to parse (or isn't an object) and unbalanced spans advance
    // by one so a valid inner object still wins — but failed attempts
    // are capped, so a crafted `{{{{…` comment cannot force a rescan
    // per brace.
    const MAX_FAILED_CANDIDATES: usize = 64;
    let bytes = comment.as_bytes();
    let mut best: Option<(usize, Value)> = None;
    let mut pos = 0usize;
    let mut failed = 0usize;
    while pos < bytes.len() {
        let Some(rel) = bytes[pos..].iter().position(|&b| b == b'{') else {
            break;
        };
        let start = pos + rel;
        let (mut depth, mut in_str, mut esc, mut end) = (0i32, false, false, None);
        for (off, &ch) in bytes[start..].iter().enumerate() {
            if in_str {
                if esc {
                    esc = false;
                } else if ch == b'\\' {
                    esc = true;
                } else if ch == b'"' {
                    in_str = false;
                }
                continue;
            }
            match ch {
                b'"' => in_str = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(start + off);
                        break;
                    }
                    if depth < 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        match end {
            Some(end) => {
                let parsed = Value::parse(&comment[start..=end])
                    .ok()
                    .filter(|v| matches!(v, Value::Object(_)));
                match parsed {
                    Some(v) => {
                        let len = end + 1 - start;
                        if best.as_ref().is_none_or(|(blen, _)| len >= *blen) {
                            best = Some((len, v));
                        }
                        pos = end + 1;
                    }
                    None => {
                        failed += 1;
                        if failed > MAX_FAILED_CANDIDATES {
                            break;
                        }
                        pos = start + 1;
                    }
                }
            }
            None => {
                failed += 1;
                if failed > MAX_FAILED_CANDIDATES {
                    break;
                }
                pos = start + 1;
            }
        }
    }
    best.map(|(_, v)| v)
}

/// Parses every `uniform <type> <name>; // {json}` line in `source`. Lines whose comment is not a
/// JSON object are skipped.
pub fn parse_uniform_comment_metadata(source: &str) -> Vec<UniformCommentMetadata> {
    let mut out = Vec::new();
    // Wrapped declarations join first (comment carried along): on
    // physical lines the continuation declarators lost their defaults.
    let joined = joined_uniform_lines_with_comments(source);
    // Block-comment start state per joined line: the code/comment
    // split must be comment-aware (split_real_line_comment), so a
    // `//` inside a carried `/* … */` span or a string literal on the
    // joined line is not taken as the metadata comment start.
    let joined_in_block = line_block_comment_starts(&joined.join("\n"));
    for (line_idx, line) in joined.iter().enumerate() {
        let line = line.as_str();
        let (code, comment) = split_real_line_comment(
            line,
            joined_in_block.get(line_idx).copied().unwrap_or(false),
        );
        let Some(comment) = comment else {
            continue;
        };
        // Split at `;`: the trailing comment belongs to the last
        // statement on the line (`uniform float a; uniform float b; //
        // {…}` annotates `b` only) — parsing the whole line as one
        // declaration produced a bogus `a; uniform float b` entry.
        // Strip comments from the code part first (a leading block
        // comment made `uniform_decl_rest` miss the declaration).
        let code_clean = strip_comments(code);
        let Some(last_segment) = code_clean
            .split([';', '}'])
            .filter(|s| !s.trim().is_empty())
            .last()
        else {
            continue;
        };
        let Some(rest) = uniform_decl_rest(last_segment.trim()) else {
            continue;
        };
        // Extract (not whole-parse) the JSON object: wrapped
        // declarations join several physical-line comments into one,
        // and plain text around the object must not drop the metadata.
        let Some(raw) = extract_comment_json_object(comment) else {
            continue;
        };
        let decl = rest.trim().trim_end_matches(';').trim();
        let Some((ty, names)) = decl.split_once(char::is_whitespace) else {
            continue;
        };
        let get_str = |k: &str| raw.get(k).and_then(Value::as_str).map(str::to_string);
        // One entry per declarator: taking only the first whitespace token kept a
        // trailing comma on it (`uniform float a, b;` → name "a,") and dropped
        // every later grouped declarator.
        for segment in split_top_level_commas(names) {
            let name = segment
                .split(['=', '['])
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches(',')
                .trim();
            if !is_ident(name) {
                continue;
            }
            out.push(UniformCommentMetadata {
                glsl_type: ty.to_string(),
                name: name.to_string(),
                material: get_str("material"),
                label: get_str("label"),
                combo: get_str("combo"),
                default: raw.get("default").cloned(),
                raw: raw.clone(),
            });
        }
    }
    out
}

/// One row of the built-in uniform table (`CPass::setupUniforms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinUniform {
    pub name: &'static str,
    pub glsl_type: &'static str,
    pub source: &'static str,
}

const fn bu(name: &'static str, glsl_type: &'static str, source: &'static str) -> BuiltinUniform {
    BuiltinUniform {
        name,
        glsl_type,
        source,
    }
}

/// Complete built-in uniform table. Rows that the doc collapses (`g_Texture0..7`,
/// `Left`/`Right`, `A` / `B`) are expanded into one entry per uniform name.
pub const WE_BUILTIN_UNIFORMS: &[BuiltinUniform] = &[
    bu(
        "g_Time",
        "float",
        "Elapsed seconds since wallpaper start (scaled by playback speed)",
    ),
    bu(
        "g_Daytime",
        "float",
        "Normalized local time of day [0,1] (0.5 = 12:00)",
    ),
    bu(
        "g_PointerPosition",
        "vec2",
        "Normalized desktop cursor position [0,1] on that monitor",
    ),
    bu(
        "g_ParallaxPosition",
        "vec2",
        "Camera parallax position [0,1]; (0.5, 0.5) when parallax is off",
    ),
    bu(
        "g_EffectTextureProjectionMatrix",
        "mat4",
        "Effect texture-space projection (identity)",
    ),
    bu(
        "g_EffectTextureProjectionMatrixInverse",
        "mat4",
        "Inverse of g_EffectTextureProjectionMatrix (identity)",
    ),
    bu(
        "g_PointerPositionLast",
        "vec2",
        "Previous frame cursor position",
    ),
    bu("g_TexelSize", "vec2", "(1/scene_width, 1/scene_height)"),
    bu(
        "g_TexelSizeHalf",
        "vec2",
        "(0.5/scene_width, 0.5/scene_height)",
    ),
    bu("g_Texture0", "sampler2D", "Bound texture unit 0"),
    bu("g_Texture1", "sampler2D", "Bound texture unit 1"),
    bu("g_Texture2", "sampler2D", "Bound texture unit 2"),
    bu("g_Texture3", "sampler2D", "Bound texture unit 3"),
    bu("g_Texture4", "sampler2D", "Bound texture unit 4"),
    bu("g_Texture5", "sampler2D", "Bound texture unit 5"),
    bu("g_Texture6", "sampler2D", "Bound texture unit 6"),
    bu("g_Texture7", "sampler2D", "Bound texture unit 7"),
    bu(
        "g_Texture0Resolution",
        "vec4",
        "(texture_w, texture_h, image_w, image_h)",
    ),
    bu(
        "g_Texture1Resolution",
        "vec4",
        "(texture_w, texture_h, image_w, image_h)",
    ),
    bu(
        "g_Texture2Resolution",
        "vec4",
        "(texture_w, texture_h, image_w, image_h)",
    ),
    bu(
        "g_Texture3Resolution",
        "vec4",
        "(texture_w, texture_h, image_w, image_h)",
    ),
    bu(
        "g_Texture4Resolution",
        "vec4",
        "(texture_w, texture_h, image_w, image_h)",
    ),
    bu(
        "g_Texture5Resolution",
        "vec4",
        "(texture_w, texture_h, image_w, image_h)",
    ),
    bu(
        "g_Texture6Resolution",
        "vec4",
        "(texture_w, texture_h, image_w, image_h)",
    ),
    bu(
        "g_Texture7Resolution",
        "vec4",
        "(texture_w, texture_h, image_w, image_h)",
    ),
    bu(
        "g_Texture0Rotation",
        "vec4",
        "Sprite sheet frame rotation/size (w1/tw, w2/tw, h2/th, h1/th)",
    ),
    bu(
        "g_Texture0Translation",
        "vec2",
        "Sprite sheet frame UV offset (frame.x/tw, frame.y/th)",
    ),
    bu("g_ModelViewProjectionMatrix", "mat4", "Pass MVP matrix"),
    bu(
        "g_EffectModelViewProjectionMatrix",
        "mat4",
        "Alias of g_ModelViewProjectionMatrix",
    ),
    bu(
        "g_ModelViewProjectionMatrixInverse",
        "mat4",
        "Inverse of pass MVP matrix",
    ),
    bu("g_ModelMatrix", "mat4", "Model matrix"),
    bu("g_ModelMatrixInverse", "mat4", "Inverse model matrix"),
    bu(
        "g_ViewProjectionMatrix",
        "mat4",
        "Camera view-projection matrix",
    ),
    bu("g_LightAmbientColor", "vec3", "scene.general.ambientcolor"),
    bu(
        "g_LightSkylightColor",
        "vec3",
        "scene.general.skylightcolor",
    ),
    bu("g_Alpha", "float", "Layer alpha"),
    bu("g_UserAlpha", "float", "Layer alpha"),
    bu("g_Brightness", "float", "Layer brightness"),
    bu("g_Color", "vec3", "Layer RGB color"),
    bu("g_CompositeColor", "vec3", "Layer RGB color"),
    bu(
        "g_CompositeAlpha",
        "float",
        "Composite-pass alpha multiplier (default 1.0)",
    ),
    bu(
        "g_CompositeOffset",
        "vec2",
        "Composite-pass pixel offset (default 0)",
    ),
    bu("g_Color4", "vec4", "Layer RGBA color"),
    bu("g_OrientationUp", "vec3", "(0,1,0)"),
    bu("g_OrientationRight", "vec3", "(1,0,0)"),
    bu("g_OrientationForward", "vec3", "(0,0,1)"),
    bu("g_ViewUp", "vec3", "(0,1,0)"),
    bu("g_ViewRight", "vec3", "(1,0,0)"),
    bu("g_EyePosition", "vec3", "(0,0,1000)"),
    bu(
        "g_RenderVar0",
        "vec4",
        "Particle (trail_length, trail_max_length, trail_min_length, 0)",
    ),
    bu(
        "g_RenderVar1",
        "vec4",
        "Particle (frame_w, frame_h, num_frames, texture_aspect_ratio)",
    ),
    bu(
        "g_AudioSpectrum16Left",
        "float[16]",
        "16-band FFT left (truongpaper-audio)",
    ),
    bu(
        "g_AudioSpectrum16Right",
        "float[16]",
        "16-band FFT right (truongpaper-audio)",
    ),
    bu(
        "g_AudioSpectrum32Left",
        "float[32]",
        "32-band FFT left (truongpaper-audio)",
    ),
    bu(
        "g_AudioSpectrum32Right",
        "float[32]",
        "32-band FFT right (truongpaper-audio)",
    ),
    bu(
        "g_AudioSpectrum64Left",
        "float[64]",
        "64-band FFT left (truongpaper-audio)",
    ),
    bu(
        "g_AudioSpectrum64Right",
        "float[64]",
        "64-band FFT right (truongpaper-audio)",
    ),
];

/// Looks up a built-in uniform by exact name.
pub fn builtin_uniform(name: &str) -> Option<&'static BuiltinUniform> {
    WE_BUILTIN_UNIFORMS.iter().find(|u| u.name == name)
}

#[cfg(test)]
mod compat_tests {
    use super::*;

    #[test]
    fn scalar_declarations_get_explicit_conversions() {
        let out = apply_scalar_conversion_compatibility(
            "\tint hit = step(a, b);\n\tuint f = (g + 1) % RES;\n\tfloat x = max(p, q);\nfloat y = float(z);\nint a = 1, b = 2;\n",
        );
        assert!(out.contains("int hit = int(step(a, b));"), "{out}");
        assert!(
            out.contains("uint f = uint(mod(float((g + 1)), float(RES)));"),
            "{out}"
        );
        assert!(out.contains("float x = float(max(p, q));"), "{out}");
        assert!(out.contains("float y = float(z);\n"), "{out}");
        // Grouped declarators: every initialiser is wrapped, uninitialised ones kept.
        assert!(out.contains("int a = int(1), b = int(2);"), "{out}");
    }

    #[test]
    fn round35_int_defines_layout_texcoord_labels_brace_depth_and_hoist() {
        // (1) Int defines: last active wins, branch-varying dropped,
        // `#undef` tracked (unconditional clears, conditional varies).
        let d = collect_int_defines(&["#define N 2\n#define N 4\n"]);
        assert_eq!(d.get("N"), Some(&4), "{d:?}");
        let d = collect_int_defines(&["#ifdef X\n#define M 2\n#else\n#define M 4\n#endif\n"]);
        assert!(!d.contains_key("M"), "{d:?}");
        let d = collect_int_defines(&["#ifdef X\n#define S 2\n#else\n#define S 2\n#endif\n"]);
        assert_eq!(d.get("S"), Some(&2), "{d:?}");
        let d = collect_int_defines(&["#define U 3\n#undef U\n"]);
        assert!(!d.contains_key("U"), "{d:?}");
        let d = collect_int_defines(&["#define U 3\n#undef U\n#define U 5\n"]);
        assert_eq!(d.get("U"), Some(&5), "{d:?}");
        let d = collect_int_defines(&["#define V 3\n#ifdef X\n#undef V\n#endif\n"]);
        assert!(!d.contains_key("V"), "{d:?}");
        // (2) `layout(...)` skipped by uniform_decl_rest on either side,
        // so sampler consumers see the type token.
        assert_eq!(
            uniform_decl_rest("uniform layout(binding = 0) sampler2D g_T;"),
            Some("sampler2D g_T;")
        );
        assert_eq!(
            uniform_decl_rest("layout(binding=0) uniform vec4 g_X;"),
            Some("vec4 g_X;")
        );
        assert_eq!(
            sampler2d_declarator_names("layout(set = 1) uniform sampler2D g_T;"),
            Some(vec!["g_T".to_string()])
        );
        assert_eq!(
            sampler2d_declarator_names("uniform layout(binding = 0) sampler2D g_T;"),
            Some(vec!["g_T".to_string()])
        );
        // (3) `%` is an arithmetic operator for texcoord truncation.
        let out = truncate_arithmetic_texcoord("void main() { vec4 c = v_TexCoord % 2.0; }\n");
        assert!(out.contains("v_TexCoord.xy %"), "{out}");
        // (5) `case`/`default` labels stripped in declared-width scans.
        let widths = declared_vector_widths(
            "void main() { switch (x) { case 1: vec4 v_C; break; default: vec2 v_D; } }\n",
        );
        assert_eq!(widths.get("v_C"), Some(&4), "{widths:?}");
        assert_eq!(widths.get("v_D"), Some(&2), "{widths:?}");
        // (4) Brace depth ignores braces inside multi-line block comments.
        let (consts, _) = collect_global_const_ints(
            &["/* {\n*/\nconst int N = 4;\nvoid f() { /* } */ const int M = 9; }\nconst int K = 2;\n"],
            &HashMap::new(),
        );
        assert_eq!(consts.get("N"), Some(&4), "{consts:?}");
        assert!(!consts.contains_key("M"), "{consts:?}");
        assert_eq!(consts.get("K"), Some(&2), "{consts:?}");
        // (6) A newline-split `uniform\nsampler2D …` starter hoists whole.
        let src = "#include \"hdr.h\"\nuniform\nsampler2D g_Texture0;\nvoid main() {}\n";
        let out = hoist_sampler_declarations(src);
        assert!(
            out.find("g_Texture0;").expect("hoisted") < out.find("#include").expect("include"),
            "{out}"
        );
    }

    #[test]
    fn round12_precision_samplers_interpolation_and_matrix_locations() {
        // Precision-qualified sampler parses as a sampler, not a UBO field
        // typed `highp` (and a precision-qualified float lands in the UBO
        // under its real type).
        assert_eq!(
            sampler2d_declarator_names("uniform highp sampler2D g_Texture0;"),
            Some(vec!["g_Texture0".to_string()])
        );
        let vert = "uniform highp sampler2D g_Texture0;\nuniform highp float u_X;\nuniform samplerCube g_Cube;\nuniform sampler2DShadow g_Shadow;\nvoid main() {}\n";
        let (v450, _, fields, _) = upgrade_to_naga_glsl450(vert, "void main() {}\n");
        assert!(
            fields
                .iter()
                .any(|f| f.name == "u_X" && f.glsl_type == "float"),
            "{fields:?}"
        );
        assert!(
            fields.iter().all(|f| f.name != "g_Texture0"
                && f.name != "g_Cube"
                && f.name != "g_Shadow"
                && f.glsl_type != "highp"),
            "{fields:?}"
        );
        assert!(v450.contains("_WeTex"), "{v450}");
        assert!(v450.contains("textureCube g_Cube_WeTex"), "{v450}");
        assert!(v450.contains("texture2DShadow g_Shadow_WeTex"), "{v450}");
        // Interpolation qualifiers on varyings convert like precision ones.
        let vert = "flat varying vec4 v_X;\nsmooth varying vec3 v_Y;\nvarying flat vec2 v_Z;\nvoid main() {}\n";
        let frag = "flat varying vec4 v_X;\nvarying vec3 v_Y;\ncentroid varying vec2 v_Z;\nvoid main() {}\n";
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(vert, frag);
        assert!(
            v450.contains("layout(location = 0) flat out vec4 v_X;"),
            "{v450}"
        );
        assert!(
            v450.contains("layout(location = 1) out vec3 v_Y;"),
            "{v450}"
        );
        assert!(
            v450.contains("layout(location = 2) flat out vec2 v_Z;"),
            "{v450}"
        );
        assert!(
            f450.contains("layout(location = 0) flat in vec4 v_X;"),
            "{f450}"
        );
        assert!(
            f450.contains("layout(location = 2) centroid in vec2 v_Z;"),
            "{f450}"
        );
        // Attribute locations advance by array length x matrix columns.
        let vert = "attribute mat4 a_M;\nattribute vec4 a_P;\nattribute vec4 a_Arr[4];\nattribute vec2 a_T;\nvoid main() {}\n";
        let (v450, _, _, _) = upgrade_to_naga_glsl450(vert, "void main() {}\n");
        assert!(v450.contains("layout(location = 0) in mat4 a_M;"), "{v450}");
        assert!(v450.contains("layout(location = 4) in vec4 a_P;"), "{v450}");
        assert!(
            v450.contains("layout(location = 5) in vec4 a_Arr[4];"),
            "{v450}"
        );
        assert!(v450.contains("layout(location = 9) in vec2 a_T;"), "{v450}");
        // Varying locations likewise: a mat4 varying occupies four.
        let vert = "varying mat4 v_M;\nvarying vec4 v_X;\nvoid main() {}\n";
        let frag = "varying mat4 v_M;\nvarying vec4 v_X;\nvoid main() {}\n";
        let (v450, _, _, _) = upgrade_to_naga_glsl450(vert, frag);
        assert!(
            v450.contains("layout(location = 4) out vec4 v_X;"),
            "{v450}"
        );
    }

    #[test]
    fn round12_modulo_indexed_width_and_target_typed_plain_statements() {
        // Vector indexing is scalar (`v[0]`), array indexing is the element
        // width (`arr[0]` of vec4) in modulo operand conversion.
        let out = apply_scalar_conversion_compatibility(
            "vec4 v;\nvec4 arr[4];\nvec2 a = v[0] % 2.0;\nvec4 b = arr[0] % 2.0;\n",
        );
        assert!(out.contains("mod(float(v[0]), float(2.0))"), "{out}");
        assert!(out.contains("mod(arr[0], vec4(float(2.0)))"), "{out}");
        // Plain assignments and returns convert target-typed, not only
        // declaration initializers.
        let out = apply_scalar_conversion_compatibility(
            "int x;\nfloat f;\nx = step(a, b);\nf = y % 2;\nif (c) x = step(a, b);\nint g() { return step(a, b); }\nfloat h() { return y % 2; }\n",
        );
        assert!(out.contains("x = int(step(a, b));"), "{out}");
        assert!(out.contains("f = float(mod(float(y), float(2)));"), "{out}");
        assert!(out.contains("if (c) x = int(step(a, b));"), "{out}");
        assert!(out.contains("return int(step(a, b));"), "{out}");
        assert!(
            out.contains("return float(mod(float(y), float(2)));"),
            "{out}"
        );
        // Truncating assignment through a call RHS uses the declared
        // return width.
        let out = apply_truncating_assignment_compatibility(
            "vec4 getPos() { return vec4(1.0); }\nvec2 d;\nd = getPos();\n",
        );
        assert!(out.contains("d = getPos().xy;"), "{out}");
    }

    #[test]
    fn modulo_operands_keep_calls_parens_and_indices() {
        assert_eq!(rewrite_modulo("f(x) % 32"), "mod(float(f(x)), float(32))");
        assert_eq!(
            rewrite_modulo("(g + 1) % modf(y)"),
            "mod(float((g + 1)), float(modf(y)))"
        );
        assert_eq!(
            rewrite_modulo("a[bit] % b.c"),
            "mod(float(a[bit]), float(b.c))"
        );
        assert_eq!(
            rewrite_modulo("get().x % 2"),
            "mod(float(get().x), float(2))"
        );
        assert_eq!(
            rewrite_modulo("a % b % c"),
            "mod(float(mod(float(a), float(b))), float(c))"
        );
        let out = apply_scalar_conversion_compatibility(
            "uint f = hash(x) % 32;\nint a = step(p, q), b;\nvec3 c = {1.0, 2.0, 3.0};\n",
        );
        assert!(
            out.contains("uint f = uint(mod(float(hash(x)), float(32)));"),
            "{out}"
        );
        assert!(out.contains("int a = int(step(p, q)), b;"), "{out}");
        assert!(out.contains("vec3 c = {1.0, 2.0, 3.0};"), "{out}");
    }

    #[test]
    fn linked_varying_assignments_mid_line_and_trailing_statements() {
        let vert = "varying vec2 v_TexCoord;\nvoid main() { v_TexCoord = a_TexCoord; x = 1.0; }\nvoid m2() { v_TexCoord += uv; y = 2.0; }\n";
        let frag = "varying vec4 v_TexCoord;\n";
        let out = apply_linked_varying_compatibility(vert, frag);
        assert!(out.contains("varying vec4 v_TexCoord;"), "{out}");
        assert!(
            out.contains("{ v_TexCoord = vec4(a_TexCoord, 0.0, 1.0); x = 1.0; }"),
            "{out}"
        );
        assert!(
            out.contains("{ v_TexCoord += vec4(uv, 0.0, 0.0); y = 2.0; }"),
            "{out}"
        );
    }

    #[test]
    fn texcoord_in_lod_and_nested_sample_args_is_truncated() {
        let out = apply_fragment_texcoord_compatibility(
            "varying vec4 v_TexCoord;\nvec4 a = texSample2DLod(t, v_TexCoord, 0.0);\nvec4 b = texture(t, uvOf(v_TexCoord));\n",
        );
        assert!(
            out.contains("texSample2DLod(t, v_TexCoord.xy, 0.0)"),
            "{out}"
        );
        assert!(out.contains("uvOf(v_TexCoord.xy)"), "{out}");
    }

    #[test]
    fn truncating_assignment_records_grouped_declarators() {
        let src = "varying vec4 v_TexCoord, v_Other;\nvarying vec2 v_NoiseCoord, v_Second;\nvoid main() {\n v_NoiseCoord = v_TexCoord;\n v_Second = v_Other;\n}\n";
        let out = apply_truncating_assignment_compatibility(src);
        assert!(out.contains("v_NoiseCoord = v_TexCoord.xy;"), "{out}");
        assert!(out.contains("v_Second = v_Other.xy;"), "{out}");
    }

    #[test]
    fn std140_covers_integer_and_bool_vector_spellings() {
        for (ty, align, size) in [
            ("ivec2", 8, 8),
            ("uvec2", 8, 8),
            ("bvec2", 8, 8),
            ("int2", 8, 8),
            ("ivec3", 16, 12),
            ("uvec3", 16, 12),
            ("bvec3", 16, 12),
            ("uint3", 16, 12),
            ("ivec4", 16, 16),
            ("uvec4", 16, 16),
            ("bvec4", 16, 16),
        ] {
            assert_eq!(
                std140_align_and_size(ty, "g_X", &HashMap::new()),
                (align, size),
                "{ty}"
            );
        }
        assert_eq!(normalize_glsl_type("uint3"), "uvec3");
        assert_eq!(normalize_glsl_type("bool2"), "bvec2");
    }

    #[test]
    fn wide_texcoord_in_arithmetic_is_truncated() {
        let out = apply_fragment_texcoord_compatibility(
            "varying vec4 v_TexCoord;\nvec2 uv = (v_TexCoord * 2.0 - 1.0) / 2.0;\nvec4 c = texSample2D(t, v_TexCoord);\nfloat a = v_TexCoord.z * 2.0;\n",
        );
        assert!(out.contains("(v_TexCoord.xy * 2.0 - 1.0)"), "{out}");
        assert!(out.contains("texSample2D(t, v_TexCoord.xy)"), "{out}");
        assert!(out.contains("v_TexCoord.z * 2.0"), "{out}");
    }

    #[test]
    fn texcoord_beside_texsample_call_keeps_vec4() {
        // `texSample2D`/`texSample2DLod` return vec4 like the other
        // sampling builtins: a texcoord multiplied by one must not
        // truncate to `.xy` (vec4 * vec2 is invalid).
        let out = apply_fragment_texcoord_compatibility(
            "varying vec4 v_TexCoord;\nvec4 c = v_TexCoord * texSample2D(t, uv);\nvec4 d = texSample2DLod(t, uv, 0.0) * v_TexCoord;\n",
        );
        assert!(out.contains("v_TexCoord * texSample2D(t, uv)"), "{out}");
        assert!(
            out.contains("texSample2DLod(t, uv, 0.0) * v_TexCoord"),
            "{out}"
        );
        assert!(!out.contains("v_TexCoord.xy"), "{out}");
    }

    #[test]
    fn modulo_extends_over_multiplicative_chain() {
        assert_eq!(rewrite_modulo("a * b % c"), "mod(float(a * b), float(c))");
        assert_eq!(
            rewrite_modulo("a + b * c % d"),
            "a + mod(float(b * c), float(d))"
        );
        assert_eq!(rewrite_modulo("a / b % c"), "mod(float(a / b), float(c))");
        // `+` at the same level is not part of the left operand.
        assert_eq!(rewrite_modulo("a + b % c"), "a + mod(float(b), float(c))");
    }

    #[test]
    fn int_expr_consumes_literal_suffixes() {
        let none: HashMap<String, i64> = HashMap::new();
        assert_eq!(eval_int_expr("16u", &none), Some(16));
        assert_eq!(eval_int_expr("0x10u", &none), Some(16));
        assert_eq!(eval_int_expr("0x10ul + 16L", &none), Some(32));
        assert_eq!(eval_int_expr("16u * 2U", &none), Some(32));
        // Shifts, bitwise ops, casts, and unary operators fold with
        // C precedence (so bracket dimensions and defines built from
        // them resolve instead of counting as 1 / dropping).
        assert_eq!(eval_int_expr("1 << 4", &none), Some(16));
        assert_eq!(eval_int_expr("256 >> 4", &none), Some(16));
        assert_eq!(eval_int_expr("(1 << 4) | 2", &none), Some(18));
        assert_eq!(eval_int_expr("0xF0 & 0x3C", &none), Some(0x30));
        assert_eq!(eval_int_expr("0xFF ^ 0x0F", &none), Some(0xF0));
        assert_eq!(eval_int_expr("~0 >> 4", &none), Some(-1));
        assert_eq!(eval_int_expr("(int)(16 >> 2)", &none), Some(4));
        assert_eq!(eval_int_expr("(uint)8 + 1", &none), Some(9));
        assert_eq!(eval_int_expr("(1 << 2) + 1 << 3", &none), Some(40));
        assert_eq!(eval_int_expr("1 << 64", &none), None);
        assert_eq!(eval_int_expr("1 << -1", &none), None);
        // Binary literals fold like hex (suffixes included).
        assert_eq!(eval_int_expr("0b1010", &none), Some(10));
        assert_eq!(eval_int_expr("0b101u + 0B11", &none), Some(8));
        // Signed define maps chain negatives (`-A` over a negative A).
        let signed: HashMap<String, i64> = [("A".to_string(), -2i64)].into_iter().collect();
        assert_eq!(eval_int_expr("-A", &signed), Some(2));
        assert_eq!(eval_int_expr("A + 5", &signed), Some(3));
    }

    #[test]
    fn grouped_metadata_yields_every_declarator() {
        let metas = parse_uniform_comment_metadata(
            "uniform\tfloat g_A, g_B[2]; // {\"material\":\"x\"}\nuniform float g_C; // {\"material\":\"y\"}\n",
        );
        let names: Vec<&str> = metas.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["g_A", "g_B", "g_C"]);
        assert!(metas.iter().all(|m| m.glsl_type == "float"));
    }

    #[test]
    fn folded_define_is_not_redefined_in_body_and_uint_arrays_pack() {
        let frag = "#define COUNT (16 * 2)\nuniform uint g_Idx[COUNT];\nuniform\tfloat g_X;\nvoid main() {}\n";
        let (_, f450, fields, _) = upgrade_to_naga_glsl450("", frag);
        assert_eq!(f450.matches("#define COUNT").count(), 1, "{f450}");
        assert!(f450.contains("#define COUNT 32"), "{f450}");
        assert!(f450.contains("uvec4 g_Idx_WeArr[COUNT];"), "{f450}");
        assert!(f450.contains("uint g_Idx[COUNT];"), "{f450}");
        assert!(fields.iter().any(|f| f.name == "g_X"), "{fields:?}");
    }

    #[test]
    fn round18_multidim_scalar_array_packs_flat_and_sizes() {
        let frag = "uniform float g_X[2][3];\nlayout(location = 0) out vec4 out_FragColor;\nvoid main() { out_FragColor = vec4(g_X[1][2]); }\n";
        let (_, f450, fields, _size) = upgrade_to_naga_glsl450("void main() {}\n", frag);
        assert!(f450.contains("vec4 g_X_WeArr[(2)*(3)];"), "{f450}");
        assert!(f450.contains("float g_X[2][3];"), "{f450}");
        assert!(
            f450.contains("g_X[we_i0][we_i1] = g_X_WeArr[we_i0 * (3) + we_i1].x;"),
            "{f450}"
        );
        // std140 size is the full product at vec4 stride.
        let f = fields.iter().find(|f| f.name == "g_X[2][3]").unwrap();
        assert_eq!(f.byte_size, 16 * 6, "{fields:?}");
        // NOTE: no strict naga assertion here — naga's GLSL frontend
        // reverses nested-array dimensions (`float g_X[2][3]` reads
        // the inner size as 2), so even the author's own `g_X[1][2]`
        // fails its validator; that quirk predates this packing. The
        // generated declarations/loops themselves are valid GLSL 450
        // (asserted textually above).
    }

    #[test]
    fn round18_std140_matrix_sizes_from_spelling() {
        assert_eq!(std140_scalar_align_and_size("mat2x4"), (16, 32));
        assert_eq!(std140_scalar_align_and_size("mat4x2"), (16, 64));
        assert_eq!(std140_scalar_align_and_size("mat2x3"), (16, 32));
        assert_eq!(std140_scalar_align_and_size("mat3x2"), (16, 48));
        assert_eq!(std140_scalar_align_and_size("mat3x4"), (16, 48));
        assert_eq!(std140_scalar_align_and_size("float2x4"), (16, 32));
        assert_eq!(std140_scalar_align_and_size("float4x1"), (16, 64));
        assert_eq!(std140_scalar_align_and_size("mat3"), (16, 48));
        assert_eq!(std140_scalar_align_and_size("mat4x4"), (16, 64));
        // Multi-dim uniform std140 size uses the full product.
        assert_eq!(
            std140_align_and_size("mat3x2", "g_M[2][2]", &HashMap::new()),
            (16, 48 * 4)
        );
    }

    #[test]
    fn round18_wrapped_uniform_and_multidim_locations() {
        // Wrapped grouped uniform: both declarators collected, no
        // bare continuation line leaks into the 450 body.
        let frag = "uniform vec4 g_A,\n    g_B;\nvoid main() {}\n";
        let (_, f450, fields, _) = upgrade_to_naga_glsl450("", frag);
        assert!(fields.iter().any(|f| f.name == "g_A"), "{fields:?}");
        assert!(fields.iter().any(|f| f.name == "g_B"), "{fields:?}");
        assert!(
            !f450.lines().any(|l| l.trim() == "g_B;"),
            "continuation leaked:\n{f450}"
        );
        // Multi-dim varying/attribute locations advance by product.
        let vert = "attribute vec4 a_X[2][3];\nattribute vec4 a_Y;\nvarying vec4 v_X[2][3];\nvarying vec4 v_Y;\nvoid main() {}\n";
        let frag2 = "varying vec4 v_X[2][3];\nvarying vec4 v_Y;\nvoid main() {}\n";
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(vert, frag2);
        assert!(v450.contains("layout(location = 6) in vec4 a_Y"), "{v450}");
        assert!(f450.contains("layout(location = 6) in vec4 v_Y"), "{f450}");
    }

    #[test]
    fn round18_const_int_lengths_reemitted_ahead_of_ubo() {
        let frag = "const int N = 4;\nuniform float g_A[N];\nvoid main() {}\n";
        let (_, f450, fields, _) = upgrade_to_naga_glsl450("", frag);
        let const_at = f450.find("const int N = 4;").expect("const re-emitted");
        let block_at = f450.find("layout(std140").expect("ubo block");
        assert!(const_at < block_at, "{f450}");
        assert_eq!(f450.matches("const int N").count(), 1, "{f450}");
        assert!(f450.contains("vec4 g_A_WeArr[N];"), "{f450}");
        assert!(fields.iter().any(|f| f.name == "g_A[N]"), "{fields:?}");
        // Grouped const: only the needed declarator is stripped.
        let frag = "const int N = 4, M = 9;\nuniform float g_A[N];\nvoid main() {}\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("", frag);
        assert!(f450.contains("const int N = 4;"), "{f450}");
        assert!(f450.contains("const int M = 9;"), "{f450}");
        assert_eq!(f450.matches("const int N =").count(), 1, "{f450}");
        // A function-local shadow is left alone (and not collected
        // as the global length definition).
        let frag = "uniform float g_A[4];\nvoid main() { const int N = 2; float x = g_A[N]; }\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("", frag);
        assert!(f450.contains("const int N = 2;"), "{f450}");
        assert!(!f450.contains("const int N = 4"), "{f450}");
    }

    #[test]
    fn round19_const_int_lengths_size_uniforms_and_locations() {
        // (16) `const int N` lengths size the UBO reflection and advance
        // attribute/varying locations by N, not by 1.
        let frag = "const int N = 4;\nuniform float g_A[N];\nuniform float g_B;\nvoid main() {}\n";
        let (_, _, fields, total) = upgrade_to_naga_glsl450("void main() {}\n", frag);
        let a = fields.iter().find(|f| f.name == "g_A[N]").expect("g_A");
        assert_eq!(a.byte_size, 64, "{fields:?}");
        let b = fields.iter().find(|f| f.name == "g_B").expect("g_B");
        assert_eq!(b.byte_offset, 64, "{fields:?}");
        assert_eq!(total, 80, "{fields:?}");
        let vert = "const int N = 4;\nattribute vec4 a_X[N];\nattribute vec4 a_Y;\nvarying vec4 v_X[N];\nvarying vec4 v_Y;\nvoid main() {}\n";
        let frag = "const int N = 4;\nvarying vec4 v_X[N];\nvarying vec4 v_Y;\nvoid main() {}\n";
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(vert, frag);
        assert!(v450.contains("layout(location = 4) in vec4 a_Y"), "{v450}");
        assert!(f450.contains("layout(location = 4) in vec4 v_Y"), "{f450}");
        // (17) Per-stage values re-emit per stage.
        let vert = "const int N = 2;\nuniform float g_A[N];\nvoid main() {}\n";
        let frag = "const int N = 3;\nvoid main() {}\n";
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(vert, frag);
        assert_eq!(v450.matches("const int N = 2;").count(), 1, "{v450}");
        assert_eq!(f450.matches("const int N = 3;").count(), 1, "{f450}");
        // Branch-varying values are left in place, not re-emitted (and
        // not stripped): both conditional originals survive below the
        // block, and neither is promoted ahead of it.
        let frag = "#ifdef BIG\nconst int N = 8;\n#else\nconst int N = 4;\n#endif\nuniform float g_A[N];\nvoid main() {}\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("void main() {}\n", frag);
        assert!(f450.contains("const int N = 8;"), "{f450}");
        assert!(f450.contains("const int N = 4;"), "{f450}");
        let block_at = f450.find("layout(std140").expect("ubo block");
        assert!(block_at < f450.find("const int N = 8;").unwrap(), "{f450}");
        // (18) Several statements on one uniform line: every declarator
        // is collected under its own name and the following code is not
        // discarded by the rewrite.
        let frag = "uniform float g_A; uniform float g_B; void main() {}\n";
        let (_, f450, fields, _) = upgrade_to_naga_glsl450("void main() {}\n", frag);
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["g_A", "g_B"], "{fields:?}");
        assert!(f450.contains("void main() {}"), "{f450}");
        assert!(f450.contains("float g_B;"), "{f450}");
        // (19) Stripping a needed const declarator preserves the rest
        // of its line.
        let frag = "const int N = 4; float g_Init = 1.0;\nuniform float g_A[N];\nvoid main() {}\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("void main() {}\n", frag);
        assert!(f450.contains("float g_Init = 1.0;"), "{f450}");
        assert_eq!(f450.matches("const int N =").count(), 1, "{f450}");
        // (21) Huge dimensions saturate and poison the stage (`#error`)
        // instead of overflowing location/size arithmetic.
        let vert = "varying vec4 v_X[4294967295];\nvarying vec4 v_Y;\nvoid main() {}\n";
        let (v450, _, _, _) = upgrade_to_naga_glsl450(vert, "void main() {}\n");
        assert!(v450.contains("#error"), "{v450}");
        let frag = "uniform float g_A[18446744073709551615];\nvoid main() {}\n";
        let (_, f450, fields, _) = upgrade_to_naga_glsl450("void main() {}\n", frag);
        assert!(f450.contains("#error"), "{f450}");
        assert!(
            fields.iter().any(|f| f.byte_size == usize::MAX),
            "{fields:?}"
        );
    }

    #[test]
    fn round18_fragment_wrap_clamps_alpha_and_blend_bounds() {
        let wgsl = "struct VsOut { @location(0) uv: vec2<f32> };\n@fragment\nfn main(in: VsOut) -> @location(0) vec4<f32> {\n    return vec4<f32>(1.0);\n}\n";
        let out = wrap_fragment_output_clamp(wgsl, -1.0, 1.0);
        assert!(
            out.contains("clamp(tp_c.rgb, vec3<f32>(-1.0), vec3<f32>(1.0))"),
            "{out}"
        );
        assert!(out.contains("tp_c.rgb == tp_c.rgb"), "{out}");
        assert!(out.contains("clamp(tp_a_nan, 0.0, 1.0)"), "{out}");
        assert!(!out.contains("tp_rgb == tp_rgb"), "{out}");
        let out = wrap_fragment_output_clamp(wgsl, 0.0, 1.0);
        assert!(out.contains("vec3<f32>(0.0), vec3<f32>(1.0)"), "{out}");
    }

    #[test]
    fn round28_fragment_wrap_attribute_args_and_matrix_aliases() {
        // Attribute-arg depth starts at the consumed `(`: params with
        // `@location(...)`/`@builtin(...)` still wrap (the old depth-0
        // scan decremented past the close and returned unwrapped).
        let wgsl = "@fragment\nfn main(@location(0) uv: vec2<f32>, @builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {\n    return vec4<f32>(1.0);\n}\n";
        let out = wrap_fragment_output_clamp(wgsl, 0.0, 1.0);
        assert!(out.contains("tp_main_clamped_impl(uv, pos)"), "{out}");
        assert!(out.contains("clamp(tp_c.rgb"), "{out}");
        // GLSL imat/umat/bmat matrix dims and columns.
        assert_eq!(parse_matrix_dims("imat4"), Some((4, 4)));
        assert_eq!(parse_matrix_dims("umat2x3"), Some((2, 3)));
        assert_eq!(parse_matrix_dims("bmat4x2"), Some((4, 2)));
        assert_eq!(matrix_columns("imat2x3"), 2);
        assert_eq!(matrix_columns("bmat4"), 4);
        assert_eq!(std140_scalar_align_and_size("imat2x3"), (16, 32));
        // HLSL matrix aliases normalize to GLSL spellings for the UBO.
        assert_eq!(normalize_glsl_type("float4x3"), "mat4x3");
        assert_eq!(normalize_glsl_type("int2x4"), "imat2x4");
        assert_eq!(normalize_glsl_type("uint3x3"), "umat3x3");
        assert_eq!(normalize_glsl_type("bool4x4"), "bmat4x4");
        // Indexed left operand scalarizes (vector indexing yields 1).
        let widths: HashMap<String, usize> = [("g_V".to_string(), 4)].into_iter().collect();
        assert_eq!(
            texcoord_left_operand_width("g_V[0]", &widths, &HashMap::new(), &HashMap::new()),
            Some(1)
        );
        // Round 29: an array-of-vectors element reads its element
        // width (scalar arrays stay scalar; a second index into the
        // element vector scalarizes again).
        let arr_src = "vec4 arr[4];\nfloat scat[4];\nvec4 g_V;\n";
        let arr_widths = declared_vector_widths(arr_src);
        let arr_elems = declared_array_element_widths(arr_src);
        assert_eq!(
            texcoord_left_operand_width("arr[i]", &arr_widths, &HashMap::new(), &arr_elems),
            Some(4)
        );
        assert_eq!(
            texcoord_left_operand_width("scat[i]", &arr_widths, &HashMap::new(), &arr_elems),
            Some(1)
        );
        assert_eq!(
            texcoord_left_operand_width("arr[i][j]", &arr_widths, &HashMap::new(), &arr_elems),
            Some(1)
        );
        // Block comments are stripped before segmenting: the fake
        // declaration inside the comment is invisible and the `;`
        // inside it does not split the real declaration.
        let joined = joined_declaration_code("/* vec4 fake; { */ vec4 real;\nvec2 w; // tail\n");
        let widths = declared_vector_widths("/* vec4 fake; */ vec4 real;\nvec2 w;\n");
        assert_eq!(widths.get("real"), Some(&4), "{joined}");
        assert_eq!(widths.get("w"), Some(&2));
        assert!(!widths.contains_key("fake"), "{joined}");
    }

    #[test]
    fn param_and_for_init_grouped_declarators_inherit_width() {
        let widths = declared_vector_widths(
            "float f(vec3 a, b) { return a.x; }\nvoid m() { for (int i = 0, j = 0; i < 3; i++) {} }\n",
        );
        assert_eq!(widths.get("a"), Some(&3));
        assert_eq!(widths.get("b"), Some(&3));
        assert_eq!(widths.get("i"), Some(&1));
        assert_eq!(widths.get("j"), Some(&1));
    }

    #[test]
    fn bare_indexed_rhs_uses_base_width() {
        let widths: HashMap<String, usize> = [("v_Y".to_string(), 4usize)].into_iter().collect();
        let no_dims: HashMap<String, usize> = HashMap::new();
        let no_fns: HashMap<String, usize> = HashMap::new();
        // Vector indexing yields a scalar.
        assert_eq!(
            widening_rhs_width("v_Y[i]", "v_X", &widths, &no_dims, &no_fns),
            Some(1)
        );
        // Array-of-vec indexing yields the element width (1-D and 2-D).
        let dims1: HashMap<String, usize> = [("v_Y".to_string(), 1usize)].into_iter().collect();
        assert_eq!(
            widening_rhs_width("v_Y[i]", "v_X", &widths, &dims1, &no_fns),
            Some(4)
        );
        let dims2: HashMap<String, usize> = [("v_Y".to_string(), 2usize)].into_iter().collect();
        assert_eq!(
            widening_rhs_width("v_Y[i][j]", "v_X", &widths, &dims2, &no_fns),
            Some(4)
        );
        // The declaration scan tells the two apart from source text.
        let arr = declared_array_names("vec4 v_Y[4];\nvec4 v_Z;\n");
        assert_eq!(arr.get("v_Y"), Some(&1));
        assert!(!arr.contains_key("v_Z"), "{arr:?}");
    }

    #[test]
    fn round8_preprocessor_conversions() {
        // Whitespace-flexible varying detection (tabs / runs of spaces).
        let out = apply_linked_varying_compatibility(
            "varying\tvec2  v_X;\nvoid main() { v_X = a; }\n",
            "varying\tvec4\tv_X;\n",
        );
        assert!(out.contains("varying vec4 v_X;"), "{out}");
        // Scalar conversion with a trailing comment.
        let out = apply_scalar_conversion_compatibility("float x = f(y); // note; more\n");
        assert!(
            out.contains("float x = float(f(y)); // note; more"),
            "{out}"
        );
        // Mixed float/int `%` converts; both-int `%` (incl. a spaced int
        // cast operand and an integer literal) keeps its `%`.
        let int_names: HashSet<String> = ["n".into(), "x".into()].into_iter().collect();
        assert_eq!(
            rewrite_modulo_typed("f % n", &int_names, &HashMap::new()),
            "mod(float(f), float(n))"
        );
        assert_eq!(
            rewrite_modulo_typed("n % f", &int_names, &HashMap::new()),
            "mod(float(n), float(f))"
        );
        assert_eq!(
            rewrite_modulo_typed("n % 32", &int_names, &HashMap::new()),
            "n % 32"
        );
        assert!(operand_is_integer_typed("int (x)", &int_names));
        assert_eq!(
            rewrite_modulo_typed("int (x) % n", &int_names, &HashMap::new()),
            "int (x) % n"
        );
        // Vector `%`: no `float(vec)`; the scalar side promotes to the
        // vector width and the vector side stays bare.
        let vec_widths: HashMap<String, usize> = [("v".to_string(), 2usize)].into_iter().collect();
        assert_eq!(
            rewrite_modulo_typed("v % 2.0", &int_names, &vec_widths),
            "mod(v, vec2(float(2.0)))"
        );
        assert_eq!(
            rewrite_modulo_typed("2.0 % v", &int_names, &vec_widths),
            "mod(vec2(float(2.0)), v)"
        );
        // Binary analysis beats the widest inner swizzle.
        let no_widths: HashMap<String, usize> = HashMap::new();
        assert_eq!(
            widening_rhs_width(
                "vec4(tmp.xyz, 1.0) * s",
                "v_X",
                &no_widths,
                &no_widths,
                &no_widths
            ),
            Some(4)
        );
        // Texcoord truncation is width-aware: never beside a vec4 operand,
        // never into textureProj, and a vec3 helper parameter wins inside
        // a sampling call (multiline signature, overload by arity).
        let out = apply_fragment_texcoord_compatibility(
            "varying vec4 v_TexCoord;\nvec4 a;\nvec2 uv2;\nvec4 c = v_TexCoord * a;\nvec2 d = v_TexCoord * uv2;\nvec4 p = textureProj(t, v_TexCoord);\nvec3 uvOf(\n vec3 v) { return v; }\nvec2 uvOf(vec2 v, float s) { return v; }\nvec4 e = texture(t, uvOf(v_TexCoord));\nvec4 g = texture(t, uvOf(v_TexCoord, 1.0));\n",
        );
        assert!(out.contains("vec4 c = v_TexCoord * a;"), "{out}");
        assert!(out.contains("vec2 d = v_TexCoord.xy * uv2;"), "{out}");
        assert!(out.contains("textureProj(t, v_TexCoord)"), "{out}");
        assert!(out.contains("uvOf(v_TexCoord.xyz)"), "{out}");
        assert!(out.contains("uvOf(v_TexCoord.xy, 1.0)"), "{out}");
    }

    #[test]
    fn round10_modulo_depth_signs_swizzles_and_texture_grad() {
        // More than 8 `%` operators: all of them rewrite.
        let many = rewrite_modulo("a % b % c % d % e % f % g % h % i % j");
        assert!(!many.contains('%'), "{many}");
        assert_eq!(many.matches("mod(").count(), 9, "{many}");
        // Unary signs strip before width classification.
        let widths: HashMap<String, usize> = [("v".to_string(), 2usize)].into_iter().collect();
        assert_eq!(modulo_operand_width("-v", &widths), Some(2));
        assert_eq!(modulo_operand_width("-(v)", &widths), Some(2));
        assert_eq!(modulo_operand_width("-vec3(1.0)", &widths), Some(3));
        // A 300-deep binary chain bottoms out at the depth cap (unknown
        // width) instead of overflowing the stack.
        let deep = "zzz+".repeat(300) + "zzz";
        assert_eq!(modulo_operand_width(&deep, &HashMap::new()), None);
        // Swizzle suffixes are not identifiers for integer-typedness.
        let int_names: HashSet<String> = ["iv".to_string()].into_iter().collect();
        assert!(operand_is_integer_typed("iv.xy + iv.z", &int_names));
        assert_eq!(
            rewrite_modulo_typed("iv.xy % 2", &int_names, &HashMap::new()),
            "iv.xy % 2"
        );
        // Precision-qualified varyings parse with their true width.
        let (kind, width, rest) = parse_varying_decl("varying highp vec4 v_X;").unwrap();
        assert_eq!((kind, width, rest), ("varying", 4, "v_X;"));
        // Tab-separated qualifiers still collect widths.
        let widths = declared_vector_widths("varying\tvec4 v_X;\nuniform\tfloat u_Y;\n");
        assert_eq!(widths.get("v_X"), Some(&4), "{widths:?}");
        // textureGrad truncates like texture; textureProjGrad is exempt.
        let out = apply_fragment_texcoord_compatibility(
            "varying vec4 v_TexCoord;\nvec4 a = textureGrad(t, v_TexCoord, dx, dy);\nvec4 b = textureProjGrad(t, v_TexCoord, dx, dy);\n",
        );
        assert!(
            out.contains("textureGrad(t, v_TexCoord.xy, dx, dy)"),
            "{out}"
        );
        assert!(
            out.contains("textureProjGrad(t, v_TexCoord, dx, dy)"),
            "{out}"
        );
    }

    #[test]
    fn round11_modulo_spaces_exponents_ternary_and_int_ctors() {
        // Whitespace before `(`/`[` and after a unary sign extracts whole.
        assert_eq!(rewrite_modulo("a % - (b)"), "mod(float(a), float(- (b)))");
        assert_eq!(
            rewrite_modulo("a % - vec2(x)"),
            "mod(vec2(float(a)), - vec2(x))"
        );
        assert_eq!(
            rewrite_modulo("f (x) % arr [0]"),
            "mod(float(f (x)), float(arr [0]))"
        );
        // int2/uint3 constructor widths in the modulo depth function.
        let none: HashMap<String, usize> = HashMap::new();
        assert_eq!(modulo_operand_width("int2(1)", &none), Some(2));
        assert_eq!(modulo_operand_width("uint3(1)", &none), Some(3));
        assert_eq!(modulo_operand_width("-uint4(1)", &none), Some(4));
        // Exponent signs are not binary operators; an identifier ending
        // in `e` is not an exponent (`value-1.0` splits at the minus).
        let widths: HashMap<String, usize> =
            [("value".to_string(), 3usize), ("w".to_string(), 2usize)]
                .into_iter()
                .collect();
        assert_eq!(modulo_operand_width("value-1.0", &widths), Some(3));
        assert_eq!(modulo_operand_width("1e-3+w", &widths), Some(2));
        assert_eq!(modulo_operand_width("1e+3+w", &widths), Some(2));
        // Ternary operands take their widest branch width.
        assert_eq!(
            modulo_operand_width("c ? vec4(1.0) : vec2(1.0)", &none),
            Some(4)
        );
        assert_eq!(
            modulo_operand_width("c ? vec2(1.0) : vec3(1.0)", &none),
            Some(3)
        );
    }

    #[test]
    fn round11_scalar_decl_qualifiers_and_int_vector_types() {
        let out = apply_scalar_conversion_compatibility(
            "const float k = step(a, b);\nhighp vec3 c = g;\nconst highp int2 v = h;\nuint3 u = q;\n",
        );
        assert!(out.contains("const float k = float(step(a, b));"), "{out}");
        assert!(out.contains("highp vec3 c = vec3(g);"), "{out}");
        assert!(out.contains("const highp int2 v = int2(h);"), "{out}");
        assert!(out.contains("uint3 u = uint3(q);"), "{out}");
    }

    #[test]
    fn round11_precision_varyings_get_consistent_locations() {
        let vert = "highp varying vec4 v_X;\nvarying highp vec3 v_Y;\nvoid main() {}\n";
        let frag = "varying vec4 v_X;\nhighp varying vec3 v_Y;\nvoid main() {}\n";
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(vert, frag);
        assert!(
            v450.contains("layout(location = 0) out vec4 v_X;"),
            "{v450}"
        );
        assert!(f450.contains("layout(location = 0) in vec4 v_X;"), "{f450}");
        assert!(
            v450.contains("layout(location = 1) out vec3 v_Y;"),
            "{v450}"
        );
        assert!(f450.contains("layout(location = 1) in vec3 v_Y;"), "{f450}");
        assert!(!v450.contains("highp varying"), "{v450}");
        assert!(!f450.contains("highp varying"), "{f450}");
    }

    #[test]
    fn round11_widening_ctor_postfix_and_bare_call_returns() {
        let none: HashMap<String, usize> = HashMap::new();
        // Constructor postfix decides the width, not the constructor.
        assert_eq!(
            widening_rhs_width("vec4(x).xyz", "v_X", &none, &none, &none),
            Some(3)
        );
        assert_eq!(
            widening_rhs_width("vec4(x).xy", "v_X", &none, &none, &none),
            Some(2)
        );
        assert_eq!(
            widening_rhs_width("vec4(x)[0]", "v_X", &none, &none, &none),
            Some(1)
        );
        // Binary analysis still wins over a postfix operand.
        assert_eq!(
            widening_rhs_width("vec4(x).xyz + vec4(y)", "v_X", &none, &none, &none),
            Some(4)
        );
        // Declared function return widths; unknown calls fail closed at 4.
        let fns = declared_function_return_widths(
            "vec3 getPos() { return vec3(0.0); }\nfloat scalar(float x) { return x; }\nvec4 tex(vec2 uv);\n",
        );
        assert_eq!(fns.get("getPos"), Some(&3));
        assert_eq!(fns.get("scalar"), Some(&1));
        assert_eq!(fns.get("tex"), Some(&4));
        assert_eq!(
            widening_rhs_width("getPos()", "v_X", &none, &none, &fns),
            Some(3)
        );
        assert_eq!(
            widening_rhs_width("mystery()", "v_X", &none, &none, &fns),
            Some(4)
        );
        // A declared vec2 return widens with two fillers end-to-end.
        let out = apply_linked_varying_compatibility(
            "varying vec2 v_X;\nvec2 getUv() { return vec2(0.0); }\nvoid main() { v_X = getUv(); }\n",
            "varying vec4 v_X;\n",
        );
        assert!(out.contains("v_X = vec4(getUv(), 0.0, 1.0);"), "{out}");
    }

    #[test]
    fn round14_member_indexed_lhs_modulo_compound_and_for_init() {
        // Member/indexed LHS resolve through the base declaration's family.
        let out = apply_scalar_conversion_compatibility(
            "vec3 c;\nint arr[4];\nc.x = step(a, b);\narr[i] = step(a, b);\nc.xy = g;\n",
        );
        assert!(out.contains("c.x = float(step(a, b));"), "{out}");
        assert!(out.contains("arr[i] = int(step(a, b));"), "{out}");
        assert!(out.contains("c.xy = vec2(g);"), "{out}");
        // Compound %= goes through the typed modulo rewrite.
        let out = apply_scalar_conversion_compatibility("float x;\nx %= 2.0;\nint n;\nn %= 3;\n");
        assert!(
            out.contains("x = float(mod(float(x), float(2.0)));"),
            "{out}"
        );
        assert!(out.contains("n = int(n % 3);"), "{out}");
        // For-init declarations and plain assignments convert (segmenters
        // are paren-depth-aware, so the header clauses stay together and
        // the body statement after the header converts too).
        let out = apply_scalar_conversion_compatibility(
            "int x;\nvoid m() { for (int i = step(a, b); i < 3; i++) x = step(a, b); }\n",
        );
        assert!(out.contains("int i = int(step(a, b))"), "{out}");
        assert!(out.contains("x = int(step(a, b));"), "{out}");
        let out = apply_scalar_conversion_compatibility(
            "int i;\nvoid m() { for (i = step(a, b); i < 3; i++) {} }\n",
        );
        assert!(out.contains("for (i = int(step(a, b));"), "{out}");
    }

    #[test]
    fn round14_truncating_index_swizzle_helper_exprs_and_linked_widening() {
        // Index+swizzle combined LHS truncates at the swizzle width.
        let out = apply_truncating_assignment_compatibility(
            "vec4 arr[4];\nvec4 wide;\nvoid m() { arr[0].xy = wide; }\n",
        );
        assert!(out.contains("arr[0].xy = wide.xy;"), "{out}");
        // Helper width applies through unary/binary argument expressions:
        // a vec4 helper takes `-v_TexCoord` / `v_TexCoord * s` untruncated,
        // a vec2 helper truncates the same shapes to `.xy`.
        let src = "varying vec4 v_TexCoord;\nvec4 up(vec4 v) { return v; }\nvec2 dn(vec2 v) { return v; }\nfloat s;\nvec4 a = up(-v_TexCoord);\nvec4 b = up(v_TexCoord * s);\nvec4 c = up(s * v_TexCoord);\nvec4 d = dn(-v_TexCoord);\nvec4 e = dn(v_TexCoord * s);\n";
        let out = apply_fragment_texcoord_compatibility(src);
        assert!(out.contains("up(-v_TexCoord)"), "{out}");
        assert!(out.contains("up(v_TexCoord * s)"), "{out}");
        assert!(out.contains("up(s * v_TexCoord)"), "{out}");
        assert!(out.contains("dn(-v_TexCoord.xy)"), "{out}");
        assert!(out.contains("dn(v_TexCoord.xy * s)"), "{out}");
        // Upgraded LHS plus a narrow operand: widen the operand, do not
        // skip the assignment as already width-4.
        let out = apply_linked_varying_compatibility(
            "varying vec2 v_X;\nvec2 uv;\nvoid main() { v_X = v_X + uv; }\n",
            "varying vec4 v_X;\n",
        );
        assert!(out.contains("v_X = v_X + vec4(uv, 0.0, 0.0);"), "{out}");
    }

    #[test]
    fn round14_shadowed_widths_drop_and_multiline_statements_convert() {
        // Conflicting widths for one name (shadowing) drop it entirely.
        let widths = declared_vector_widths("vec3 c;\nfloat f() { vec2 c; return c; }\nvec4 ok;\n");
        assert!(!widths.contains_key("c"), "{widths:?}");
        assert_eq!(widths.get("ok"), Some(&4), "{widths:?}");
        // Statements split across lines convert as joined logical lines,
        // with the output newline count preserved.
        let src = "float x =\n step(a, b);\nint y;\ny =\n step(a, b);\n";
        let out = apply_scalar_conversion_compatibility(src);
        assert!(out.contains("float x = float(step(a, b))"), "{out}");
        assert!(out.contains("y = int(step(a, b))"), "{out}");
        assert_eq!(
            out.matches('\n').count(),
            src.matches('\n').count(),
            "{out}"
        );
        // A chunk spanning a function boundary attributes each return to
        // its own enclosing function (not the chunk-start line's).
        let out = apply_scalar_conversion_compatibility(
            "vec2 f2(vec2 v) {\n return v;\n}\nfloat f() {\n return dot(a, b);\n}\n",
        );
        assert!(out.contains("return float(dot(a, b));"), "{out}");
        assert!(out.contains("return v;"), "{out}");
        let src = "vec4 wide;\nvec2 d;\nd =\n wide;\n";
        let out = apply_truncating_assignment_compatibility(src);
        assert!(out.contains("d = wide.xy"), "{out}");
        assert_eq!(
            out.matches('\n').count(),
            src.matches('\n').count(),
            "{out}"
        );
    }

    #[test]
    fn round16_linked_scalar_postfix_split_assignments_and_call_args() {
        let vert = |rhs: &str| {
            format!(
                "varying vec2 v_X;\nvec4 getPos() {{ return vec4(0.0); }}\nvoid main() {{ vec4 arr[4]; v_X = {rhs}; }}"
            )
        };
        let frag = "varying vec4 v_X;\nvoid main() { }\n";
        // Scalar LHS postfixes take three fillers, not two.
        let out = apply_linked_varying_compatibility(&vert("arr[i].x"), frag);
        assert!(
            out.contains("v_X = vec4(arr[i].x, 0.0, 0.0, 1.0);"),
            "{out}"
        );
        let out = apply_linked_varying_compatibility(&vert("getPos()[0]"), frag);
        assert!(
            out.contains("v_X = vec4(getPos()[0], 0.0, 0.0, 1.0);"),
            "{out}"
        );
        // Split-after-`=` assignment converts as one logical line.
        let vert_split = "varying vec2 v_X;\nvoid main() { v_X =\n  vec2(1.0); }";
        let out = apply_linked_varying_compatibility(vert_split, frag);
        assert!(out.contains("v_X = vec4(vec2(1.0), 0.0, 1.0);"), "{out}");
        // Binary narrowing is per call argument, never across commas.
        let out = apply_linked_varying_compatibility(&vert("g(v_X + uv, s)"), frag);
        assert!(out.contains("g(v_X + vec4(uv, 0.0, 0.0), s)"), "{out}");
        let out = apply_linked_varying_compatibility(&vert("g(a, v_X + uv)"), frag);
        assert!(out.contains("g(a, v_X + vec4(uv, 0.0, 0.0))"), "{out}");
        // Shadow conflicts drop the name in both collectors: a plain
        // declaration after an array drops its array shape, and a
        // non-integer declaration drops an integer name.
        assert!(!declared_array_names("vec4 a[4];\nfloat a;\n").contains_key("a"));
        assert!(declared_array_names("vec4 a[4];\n").contains_key("a"));
        assert!(!declared_integer_names("int x;\nfloat x;\n").contains("x"));
        assert!(declared_integer_names("int x;\n").contains("x"));
    }

    #[test]
    fn round20_same_line_remainders_locations_and_joined_uniform_scans() {
        // (28) A second varying / attribute / main on the same line is
        // preserved (statement split), not truncated or leaked.
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(
            "varying vec4 v_A; varying vec4 v_B;\nvoid main() {}\n",
            "varying vec2 v_A; varying vec2 v_B;\nvoid main() {}\n",
        );
        assert!(v450.contains("out vec4 v_A;"), "{v450}");
        assert!(v450.contains("out vec4 v_B;"), "{v450}");
        assert!(f450.contains("in vec2 v_A;"), "{f450}");
        assert!(f450.contains("in vec2 v_B;"), "{f450}");
        let (v450, _, _, _) = upgrade_to_naga_glsl450(
            "attribute vec4 a_pos; attribute vec4 a_norm;\nvoid main() {}\n",
            "void main() {}\n",
        );
        assert!(v450.contains("in vec4 a_pos;"), "{v450}");
        assert!(v450.contains("in vec4 a_norm;"), "{v450}");
        assert!(!v450.contains("attribute"), "{v450}");
        let (v450, _, _, _) =
            upgrade_to_naga_glsl450("varying vec4 v_A; void main() {}\n", "void main() {}\n");
        assert!(v450.contains("void main()"), "{v450}");
        // (32) A `#if 0` fragment varying consumes no location: the
        // shared inputs after it keep their vertex-stage locations.
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(
            "varying vec4 v_A;\nvarying vec4 v_B;\nvoid main() {}\n",
            "#if 0\nvarying vec2 v_X;\n#endif\nvarying vec2 v_A;\nvarying vec2 v_B;\nvoid main() {}\n",
        );
        assert!(v450.contains("location = 0"), "{v450}");
        assert!(f450.contains("location = 0) in vec2 v_A"), "{f450}");
        assert!(f450.contains("location = 1) in vec2 v_B"), "{f450}");
        assert!(!f450.contains("in vec2 v_X"), "{f450}");
        // (29) Wrapped grouped sampler declarations get extra slots for
        // every declarator (joined lines, not physical lines).
        let slots = we_extra_sampler_slots(&["uniform sampler2D g_Custom,\n g_Other;\n"]);
        assert!(slots.contains_key("g_Custom"), "{slots:?}");
        assert!(slots.contains_key("g_Other"), "{slots:?}");
        assert_ne!(slots["g_Custom"], slots["g_Other"]);
        // (33) Wrapped uniform comment metadata joins with its comment:
        // every declarator maps the defaults.
        let meta = parse_uniform_comment_metadata(
            "uniform float g_A, // {\"material\":\"speed\",\"default\":1.5}\n g_B;\nuniform float g_C,\n g_D; // {\"material\":\"other\",\"default\":2.5}\n",
        );
        let by_name: HashMap<&str, f64> = meta
            .iter()
            .filter_map(|m| {
                m.default
                    .as_ref()
                    .and_then(Value::as_f64)
                    .map(|v| (m.name.as_str(), v))
            })
            .collect();
        assert_eq!(by_name.get("g_A"), Some(&1.5), "{meta:?}");
        assert_eq!(by_name.get("g_B"), Some(&1.5), "{meta:?}");
        assert_eq!(by_name.get("g_C"), Some(&2.5), "{meta:?}");
        assert_eq!(by_name.get("g_D"), Some(&2.5), "{meta:?}");
    }

    #[test]
    fn round16_texcoord_call_neighbours_and_case_labels_and_grouped_varying() {
        // Call neighbours count at their real width: texture() and a
        // declared vec4 helper suppress the truncation.
        let frag = "varying vec4 v_TexCoord;\nuniform sampler2D t;\nvoid main() { vec4 c = v_TexCoord * texture(t, v_TexCoord.xy); }\n";
        let out = apply_fragment_texcoord_compatibility(frag);
        assert!(out.contains("v_TexCoord * texture("), "{out}");
        let frag = "varying vec4 v_TexCoord;\nvec4 helper(vec2 uv) { return vec4(uv, 0.0, 1.0); }\nvoid main() { vec4 c = v_TexCoord * helper(v_TexCoord.xy); }\n";
        let out = apply_fragment_texcoord_compatibility(frag);
        assert!(out.contains("v_TexCoord * helper("), "{out}");
        // Case/default labels are stripped for plain-assignment cores.
        let out = apply_scalar_conversion_compatibility(
            "int x;\nvoid f() { switch (y) { case 0: x = step(a, b); break; default: x = step(a, b); } }",
        );
        assert!(out.contains("case 0: x = int(step(a, b));"), "{out}");
        assert!(out.contains("default: x = int(step(a, b));"), "{out}");
        // Grouped varying split after a comma converts per declarator.
        let vert = "varying vec4 v_A,\n    v_B;\nvoid main() {}\n";
        let frag = "varying vec4 v_A,\n    v_B;\nvoid main() {}\n";
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(vert, frag);
        assert!(
            v450.contains("layout(location = 0) out vec4 v_A;"),
            "{v450}"
        );
        assert!(
            v450.contains("layout(location = 1) out vec4 v_B;"),
            "{v450}"
        );
        assert!(f450.contains("layout(location = 0) in vec4 v_A;"), "{f450}");
        assert!(f450.contains("layout(location = 1) in vec4 v_B;"), "{f450}");
        assert!(!v450.contains("\n    v_B;"), "{v450}");
    }

    #[test]
    fn round21_joined_scans_sequential_activity_and_pending_joins() {
        // (22) Wrapped grouped varyings join in both stages: the
        // continuation declarator upgrades instead of orphaning as a
        // bare `v_B;`, and a fragment continuation on the vec4 list
        // is not missed.
        let vert = "varying vec2 v_A,\n v_B;\nvoid main() { v_A = vec2(1.0); v_B = vec2(2.0); }\n";
        let frag = "varying vec4 v_A,\n v_B;\nvoid main() {}\n";
        let out = apply_linked_varying_compatibility(vert, frag);
        assert!(out.contains("varying vec4 v_A;"), "{out}");
        assert!(out.contains("varying vec4 v_B;"), "{out}");
        assert!(!out.lines().any(|l| l.trim() == "v_B;"), "{out}");
        let vert = "varying vec2 v_B;\nvoid main() { v_B = vec2(1.0); }\n";
        let out = apply_linked_varying_compatibility(vert, frag);
        assert!(out.contains("varying vec4 v_B;"), "{out}");
        // (26) Wrapped wide texcoord on a continuation line truncates.
        let frag =
            "varying vec4 v_A,\n v_TexCoord;\nvoid main() { vec4 c = v_TexCoord + CAST2(1.0); }\n";
        let out = apply_fragment_texcoord_compatibility(frag);
        assert!(out.contains("v_TexCoord.xy + CAST2("), "{out}");
        // (23) A wrapped sampler declaration hoists whole, above the
        // include line the expansion would otherwise split it at.
        let src =
            "#include \"hdr.h\"\nuniform sampler2D g_Texture0,\n g_Texture1;\nvoid main() {}\n";
        let out = hoist_sampler_declarations(src);
        let include_at = out.find("#include").expect("include line");
        let cont_at = out.find("g_Texture1;").expect("continuation hoisted");
        assert!(cont_at < include_at, "{out}");
        let src = "#include \"hdr.h\"\nuniform sampler2D\n g_Texture0;\nvoid main() {}\n";
        let out = hoist_sampler_declarations(src);
        assert!(
            out.find("g_Texture0;").expect("hoisted") < out.find("#include").expect("include"),
            "{out}"
        );
        // (27) Rule 2 combo activation sees wrapped grouped samplers
        // and their joined comments.
        let bound = [false, true, false, false, false, false, false, false];
        let combos = shader_combos(
            &["uniform sampler2D g_Texture1,\n g_Texture2; // {\"combo\":\"USE_MASK\"}\n"],
            &HashMap::new(),
            None,
            &bound,
        );
        assert_eq!(combos.get("USE_MASK"), Some(&1), "{combos:?}");
        let combos = shader_combos(
            &["uniform sampler2D g_Texture1, // {\"combo\":\"USE_MASK2\"}\n g_Texture2;\n"],
            &HashMap::new(),
            None,
            &bound,
        );
        assert_eq!(combos.get("USE_MASK2"), Some(&1), "{combos:?}");
        // (28) Joined plain+JSON comments still yield their metadata
        // (last JSON object wins).
        let meta = parse_uniform_comment_metadata(
            "uniform float g_A, // speed\n g_B; // {\"default\":2.5}\nuniform float g_C; // {\"default\":1.0} {\"default\":2.0}\n",
        );
        let by_name: HashMap<&str, f64> = meta
            .iter()
            .filter_map(|m| {
                m.default
                    .as_ref()
                    .and_then(Value::as_f64)
                    .map(|v| (m.name.as_str(), v))
            })
            .collect();
        assert_eq!(by_name.get("g_A"), Some(&2.5), "{meta:?}");
        assert_eq!(by_name.get("g_B"), Some(&2.5), "{meta:?}");
        assert_eq!(by_name.get("g_C"), Some(&2.0), "{meta:?}");
        // (24) Activity is per-stage sequential: a define after the
        // branch, a #undef, or a define from the other stage does not
        // activate it (inactive varyings consume no location).
        let vert = "#define ONLYVERTEX 1\nvarying vec4 v_A;\nvarying vec4 v_B;\nvoid main() {}\n";
        let frag = "#define LIVE 1\n#ifdef LIVE\nvarying vec2 v_A;\n#endif\n#ifdef LATER\nvarying vec2 v_X;\n#endif\n#ifdef ONLYVERTEX\nvarying vec2 v_Z;\n#endif\n#define LATER 1\n#define TMP 1\n#undef TMP\n#ifdef TMP\nvarying vec2 v_Y;\n#endif\nvarying vec2 v_B;\nvoid main() {}\n";
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(vert, frag);
        assert!(f450.contains("location = 0) in vec2 v_A"), "{f450}");
        assert!(f450.contains("location = 1) in vec2 v_B"), "{f450}");
        assert!(!f450.contains("in vec2 v_X"), "{f450}");
        assert!(!f450.contains("in vec2 v_Y"), "{f450}");
        assert!(!f450.contains("in vec2 v_Z"), "{f450}");
        assert!(v450.contains("location = 0"), "{v450}");
        // (25) A pending same-line remainder starting a wrapped
        // varying joins its continuation line in the 450 rewrite.
        let vert = "attribute vec4 a_pos; varying vec3 v_A,\n v_B;\nvoid main() {}\n";
        let frag = "varying vec3 v_A;\nvarying vec3 v_B;\nvoid main() {}\n";
        let (v450, _, _, _) = upgrade_to_naga_glsl450(vert, frag);
        assert!(v450.contains("vec3 v_A;"), "{v450}");
        assert!(v450.contains("vec3 v_B;"), "{v450}");
        assert!(!v450.lines().any(|l| l.trim() == "v_B;"), "{v450}");
    }

    #[test]
    fn round22_attribute_main_joined_scans_and_chunk_comments() {
        // (22) Wrapped attribute declarations join in the 450 rewrite
        // and in the shared reflection parser.
        let vert = "attribute vec4 a_P,\n a_T;\nvoid main() {}\n";
        let (v450, _, _, _) = upgrade_to_naga_glsl450(vert, "void main() {}\n");
        assert!(v450.contains("a_P"), "{v450}");
        assert!(v450.contains("a_T"), "{v450}");
        assert!(!v450.lines().any(|l| l.trim() == "a_T;"), "{v450}");
        let decls = attribute_declarations(vert);
        assert_eq!(
            decls,
            vec![
                (0, "vec4".to_string(), "a_P".to_string()),
                (1, "vec4".to_string(), "a_T".to_string())
            ]
        );
        // (23) Joined-line declaration scans record continuation
        // declarators in all four declared_* maps.
        let widths = declared_vector_widths("vec4 w1,\n w2;\nvoid m() { vec2 d = w2; }\n");
        assert_eq!(widths.get("w1"), Some(&4), "{widths:?}");
        assert_eq!(widths.get("w2"), Some(&4), "{widths:?}");
        let arrays = declared_array_names("vec4 a1[2],\n a2[3];\n");
        assert_eq!(arrays.get("a2"), Some(&1), "{arrays:?}");
        let ints = declared_integer_names("int i1,\n i2;\n");
        assert!(ints.contains("i2"), "{ints:?}");
        let scalars = declared_scalar_types("float f1,\n f2;\n");
        assert_eq!(
            scalars.get("f2").map(|s| s.as_str()),
            Some("float"),
            "{scalars:?}"
        );
        let out = apply_truncating_assignment_compatibility(
            "vec4 w1,\n w2;\nvoid m() { vec2 d; d = w2; }\n",
        );
        assert!(out.contains("d = w2.xy;"), "{out}");
        // (24) Scalar-array injection finds main same-line after code,
        // with extra whitespace, and split across lines.
        for main_src in [
            "void  main() { out_FragColor = vec4(g_X[0]); }\n",
            "void main(\n) { out_FragColor = vec4(g_X[0]); }\n",
            "void\nmain() { out_FragColor = vec4(g_X[0]); }\n",
        ] {
            let frag = format!(
                "uniform float g_X[2];\nlayout(location = 0) out vec4 out_FragColor;\n{main_src}"
            );
            let (_, f450, _, _) = upgrade_to_naga_glsl450("", &frag);
            assert!(
                f450.contains("g_X[we_i] = g_X_WeArr[we_i].x;"),
                "{main_src} -> {f450}"
            );
        }
        let frag = "uniform float g_X[2];\nlayout(location = 0) out vec4 out_FragColor;\nvoid h() {} void main() { out_FragColor = vec4(g_X[0]); }\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("", frag);
        assert!(
            f450.contains("g_X[we_i] = g_X_WeArr[we_i].x;"),
            "same-line main -> {f450}"
        );
        // (26) Comment lines inside a wrapped statement do not flush
        // the logical chunk.
        let chunks = logical_line_chunks("void m() {\n v_X =\n// pair\n uv;\n}\n");
        assert!(
            chunks
                .iter()
                .any(|(_, c)| c.contains("v_X =") && c.contains("// pair") && c.contains("uv;")),
            "{chunks:?}"
        );
        let out = apply_linked_varying_compatibility(
            "varying vec2 v_X;\nvoid main() { v_X =\n//pair\nuv; }\n",
            "varying vec4 v_X;\nvoid main() {}\n",
        );
        assert!(out.contains("vec4(uv, 0.0, 1.0)"), "{out}");
        let out =
            apply_scalar_conversion_compatibility("void m() { int x = step(\n//t\na, b); }\n");
        assert!(out.contains("int(step("), "{out}");
        // (27) `do`-prefixed statements widen/truncate like plain ones.
        let out = apply_linked_varying_compatibility(
            "varying vec2 v_X;\nvoid m() { do v_X = uv; while (c); }\n",
            "varying vec4 v_X;\nvoid main() {}\n",
        );
        assert!(out.contains("vec4(uv, 0.0, 1.0)"), "{out}");
        let out = apply_truncating_assignment_compatibility(
            "vec4 w;\nvoid m() { vec2 d; do d = w; while (c); }\n",
        );
        assert!(out.contains("d = w.xy;"), "{out}");
        // A directive right after a block opening is not inside a
        // pending statement: it stays its own chunk and the following
        // declaration still converts.
        let out = apply_scalar_conversion_compatibility(
            "void main() {\n#define ALIAS g_Arr\n\tuint idx = v_TexCoord.x * 16.0;\n}\n",
        );
        assert!(
            out.contains("uint idx = uint(v_TexCoord.x * 16.0);"),
            "{out}"
        );
    }

    #[test]
    fn round22_include_at_eof_is_capped_on_cold_path() {
        // (25) An oversized include as the last line fails closed: the
        // cold append path checks the cap after appending (the loop-top
        // check never runs again at EOF).
        let dir = std::env::temp_dir().join(format!(
            "truongpaper-round22-include-{}",
            std::process::id()
        ));
        let shaders = dir.join("shaders");
        std::fs::create_dir_all(&shaders).unwrap();
        std::fs::create_dir_all(dir.join("core")).unwrap();
        let big = "//x\n".repeat(1_300_000); // ~5.2 MB > 4 MiB cap
        std::fs::write(shaders.join("h.h"), &big).unwrap();
        let vfs =
            truongpaper_we_formats::vfs::WeVirtualFileSystem::mount(dir.clone(), dir.join("core"));
        let result = expand_includes(&vfs, "#include \"h.h\"\n");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(result.is_err(), "oversized EOF include must fail closed");
    }

    #[test]
    fn round23_declared_widths_qualifiers_eval_and_texcoord() {
        // (27) Interpolation qualifiers stripped in declared-* scans.
        for q in ["flat", "smooth", "centroid", "noperspective", "sample"] {
            let src = format!("{q} varying vec4 v_Color;\n");
            assert_eq!(declared_vector_widths(&src).get("v_Color"), Some(&4), "{q}");
        }
        assert!(declared_integer_names("flat in int g_I;\n").contains("g_I"));
        assert_eq!(
            declared_array_names("flat varying vec4 v_A[2][3];\n").get("v_A"),
            Some(&2)
        );
        // (28) Overflow div/rem fail closed instead of panicking.
        let empty = HashMap::new();
        assert_eq!(
            eval_int_expr("(-9223372036854775807 - 1) / -1", &empty),
            None
        );
        assert_eq!(
            eval_int_expr("(-9223372036854775807 - 1) % -1", &empty),
            None
        );
        assert_eq!(eval_int_expr("8 / 2", &empty), Some(4));
        // (31) Constructor interiors are not widened; helper calls are.
        let widths: HashMap<String, usize> =
            HashMap::from([("v_X".to_string(), 4), ("uv".to_string(), 2)]);
        let no_dims: HashMap<String, usize> = HashMap::new();
        assert_eq!(
            widen_narrow_binary_operand_depth(
                "vec4(v_X + uv, 1.0, 1.0)",
                "v_X",
                &widths,
                &no_dims,
                &no_dims,
                0,
                4,
            ),
            None
        );
        assert!(widen_narrow_binary_operand_depth(
            "f(v_X + uv)",
            "v_X",
            &widths,
            &no_dims,
            &no_dims,
            0,
            4,
        )
        .is_some());
        // (32) Preseeded texcoord rewrite is identifier-boundary aware.
        let out = apply_fragment_texcoord_compatibility(
            "varying vec4 v_TexCoord;\nvoid main() { x = my_v_TexCoord + CAST2(y); z = v_TexCoord + CAST2(y); }\n",
        );
        assert!(out.contains("my_v_TexCoord + CAST2(y)"), "{out}");
        assert!(!out.contains("my_v_TexCoord.xy"), "{out}");
        assert!(out.contains("v_TexCoord.xy + CAST2(y)"), "{out}");
    }

    #[test]
    fn round23_uniform_requeue_vertex_in_and_per_stage_defines() {
        // (29) Same-line varying after a uniform converts (requeued),
        // instead of leaking verbatim `varying` into GLSL 450.
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(
            "uniform float g_A; varying vec4 v_X;\nvoid main() { }\n",
            "uniform float g_B; varying vec4 v_X;\nvoid main() { }\n",
        );
        assert!(
            v450.contains("layout(location = 0) out vec4 v_X;"),
            "{v450}"
        );
        assert!(f450.contains("layout(location = 0) in vec4 v_X;"), "{f450}");
        assert!(!v450.contains("varying vec4"), "{v450}");
        assert!(!f450.contains("varying vec4"), "{f450}");
        // Mid-line uniform after a same-line global is dropped to the UBO.
        let (v450, _, _, _) = upgrade_to_naga_glsl450(
            "float g_G; uniform float g_A;\nvoid main() { }\n",
            "void main() { }\n",
        );
        assert!(v450.contains("float g_G;"), "{v450}");
        assert!(!v450.contains("uniform float g_A;"), "{v450}");
        assert!(v450.contains("g_A"), "{v450}");
        // (33) Modern vertex `in` gets an attribute location.
        let (v450, _, _, _) = upgrade_to_naga_glsl450(
            "in vec3 a_Position;\nvoid main() { }\n",
            "void main() { }\n",
        );
        assert!(
            v450.contains("layout(location = 0) in vec3 a_Position;"),
            "{v450}"
        );
        // (30) Fragment-only array sized by the fragment's own `#define N`.
        let (_, _, fields, _) = upgrade_to_naga_glsl450(
            "#define N 2\nvoid main() { }\n",
            "#define N 4\nuniform float g_B[N];\nvoid main() { }\n",
        );
        let g_b = fields.iter().find(|f| f.name.starts_with("g_B")).unwrap();
        assert_eq!(g_b.byte_size, 64, "{fields:?}");
    }

    #[test]
    fn round24_attribute_in_directives_and_same_line_order() {
        // (20) The shared reflection parser accepts vertex `in` like
        // the rewrite: matrix/array locations advance identically.
        let decls = attribute_declarations(
            "in vec3 a_Position;\nin mat4 a_M;\nattribute vec4 a_P;\nflat in vec2 a_T;\n",
        );
        assert_eq!(
            decls,
            vec![
                (0, "vec3".to_string(), "a_Position".to_string()),
                (1, "mat4".to_string(), "a_M".to_string()),
                (5, "vec4".to_string(), "a_P".to_string()),
                (6, "vec2".to_string(), "a_T".to_string()),
            ]
        );
        // `const int` array lengths size attributes in reflection
        // exactly like the rewrite's stage environment.
        let decls = attribute_declarations(
            "const int N = 4;\nattribute vec4 a_X[N];\nattribute vec4 a_Y;\n",
        );
        assert_eq!(
            decls.last().map(|d| d.0),
            Some(4),
            "const-int sized attribute must advance 4 slots: {decls:?}"
        );
        // (30) `flat in` converts with a location in the rewrite.
        let (v450, _, _, _) = upgrade_to_naga_glsl450(
            "flat in vec3 a_Position;\nvoid main() { }\n",
            "void main() { }\n",
        );
        assert!(
            v450.contains("layout(location = 0) in vec3 a_Position;"),
            "{v450}"
        );
        // (21) Scalar-array main injection processes the same-line
        // prefix declarations first instead of emitting them verbatim.
        let frag = "layout(location = 0) out vec4 out_FragColor;\nuniform float g_X[2]; void main() { out_FragColor = vec4(g_X[0]); }\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("", frag);
        assert!(
            f450.contains("g_X[we_i] = g_X_WeArr[we_i].x;"),
            "same-line prefix injection -> {f450}"
        );
        assert!(
            !f450.contains("uniform float g_X[2]; void main"),
            "prefix leaked verbatim -> {f450}"
        );
        let init_at = f450.find("g_X[we_i]").expect("init");
        let main_at = f450.rfind("void main").expect("main");
        assert!(init_at > main_at, "init must land inside main: {f450}");
        // (22) The uniform branch requeues a same-line `main` chunk
        // after the varying chunk that precedes it, so the layout
        // declaration precedes its use in `main`.
        let frag = "layout(location = 0) out vec4 out_FragColor;\nuniform float g_U; varying vec2 v_A; void main() { out_FragColor = vec4(v_A, 0.0, 1.0); }\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("varying vec2 v_A;\nvoid main() { }\n", frag);
        let loc_at = f450
            .find("layout(location = 0) in vec2 v_A;")
            .expect("varying");
        let main_at = f450.find("void main").expect("main");
        assert!(loc_at < main_at, "varying must precede main: {f450}");
        // (23) Whitespace after `#` in directives.
        assert_eq!(directive_rest("# define N 4", "define"), Some(" N 4"));
        assert_eq!(
            directive_rest("#include \"h.h\"", "include"),
            Some(" \"h.h\"")
        );
        assert_eq!(directive_rest("# version 450", "version"), Some(" 450"));
        assert_eq!(
            directive_rest("# require LightingV1", "require"),
            Some(" LightingV1")
        );
        assert_eq!(directive_keyword("# ifdef X"), Some("ifdef"));
        // `# define` sizes a fragment array through the folded
        // per-stage environment.
        let (_, _, fields, _) = upgrade_to_naga_glsl450(
            "void main() { }\n",
            "# define N 4\nuniform float g_B[N];\nvoid main() { }\n",
        );
        let g_b = fields.iter().find(|f| f.name.starts_with("g_B")).unwrap();
        assert_eq!(g_b.byte_size, 64, "{fields:?}");
        // `# version` lines are stripped by the rewrite (no second
        // version directive leaks into the 450 output).
        let (_, f450, _, _) = upgrade_to_naga_glsl450(
            "void main() { }\n",
            "# version 330\nlayout(location = 0) out vec4 out_FragColor;\nvoid main() { out_FragColor = vec4(1.0); }\n",
        );
        assert_eq!(
            f450.matches("#version").count(),
            1,
            "duplicate version leaked: {f450}"
        );
        // `#require` with whitespace after `#` still gets the stub.
        let vfs = truongpaper_we_formats::vfs::WeVirtualFileSystem::mount(
            std::env::temp_dir(),
            std::env::temp_dir().join("truongpaper-test-core"),
        );
        let out = prepare_shader_stage(
            &vfs,
            "# require LightingV1\nvoid main() {}\n",
            WeShaderStage::Fragment,
            &HashMap::new(),
        )
        .expect("stage prepare");
        assert!(out.contains("PerformLighting_V1"), "{out}");
        assert!(!out.contains("# require"), "{out}");
        // (24) Every interpolation qualifier strips in every
        // declared-* scan (statement and parameter positions).
        for q in ["flat", "smooth", "centroid", "noperspective", "sample"] {
            let src = format!("{q} varying float v_F;\n{q} varying vec4 v_A[2];\n");
            assert_eq!(
                declared_scalar_types(&src).get("v_F").map(|s| s.as_str()),
                Some("float"),
                "{q}"
            );
            assert!(declared_array_names(&src).contains_key("v_A"), "{q}");
            let psrc = format!("float f({q} vec3 v_P) {{ return v_P.x; }}\n");
            assert_eq!(declared_vector_widths(&psrc).get("v_P"), Some(&3), "{q}");
            let isrc = format!("float f({q} int g_I) {{ return 1.0; }}\n");
            assert!(declared_integer_names(&isrc).contains("g_I"), "{q}");
        }
        // (25) Div/rem by zero plus negating MIN fail closed.
        let empty: HashMap<String, i64> = HashMap::new();
        assert_eq!(eval_int_expr("1 << 4", &empty), Some(16));
        assert_eq!(eval_int_expr("5 / 0", &empty), None);
        assert_eq!(eval_int_expr("5 % 0", &empty), None);
        assert_eq!(eval_int_expr("-(-9223372036854775807 - 1)", &empty), None);
        assert_eq!(eval_int_expr("-5", &empty), Some(-5));
        // (27) Per-stage re-emitted define values stay scoped: the
        // vertex stage re-emits its own N, the fragment its own.
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(
            "#define N 2\nvoid main() { }\n",
            "#define N 4\nuniform float g_B[N];\nvoid main() { }\n",
        );
        assert!(v450.contains("#define N 2"), "{v450}");
        assert!(f450.contains("#define N 4"), "{f450}");
        // Combined: scalar-array uniform, varying and main share
        // one line — prefix converts in order, init lands in main.
        let frag = "layout(location = 0) out vec4 out_FragColor;\nuniform float g_X[2]; varying vec2 v_A; void main() { out_FragColor = vec4(v_A, g_X[0], 1.0); }\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("varying vec2 v_A;\nvoid main() { }\n", frag);
        let loc_at = f450
            .find("layout(location = 0) in vec2 v_A;")
            .expect("varying");
        let main_at = f450.find("void main").expect("main");
        let init_at = f450.find("g_X[we_i]").expect("init");
        assert!(loc_at < main_at && init_at > main_at, "{f450}");
        // (29) The arithmetic texcoord path is identifier-boundary
        // aware too: `my_v_TexCoord` is never truncated.
        let out = apply_fragment_texcoord_compatibility(
            "varying vec4 v_TexCoord;\nvoid main() { x = my_v_TexCoord * 2.0; z = v_TexCoord * 2.0; }\n",
        );
        assert!(!out.contains("my_v_TexCoord.xy"), "{out}");
        assert!(out.contains("v_TexCoord.xy * 2.0"), "{out}");
    }

    #[test]
    fn round27_int_ctor_unwrap_and_bare_uniform_starter() {
        // (9) Sign/parens/postfix unwrap in any order still recognises
        // int-vector constructors, so their `%` stays integer.
        for op in [
            "(ivec2(a, b).xy)",
            "-ivec2(a, b)",
            "(ivec2(a, b))[0]",
            "ivec2(a, b)[0]",
            "-(ivec2(a, b).xy)",
            "ivec2(a, b).xy",
        ] {
            assert!(operand_is_int_vector_ctor(op), "{op}");
        }
        assert!(!operand_is_int_vector_ctor("vec2(a, b)"));
        assert!(!operand_is_int_vector_ctor("-x"));
        for expr in ["(ivec2(a, b).xy) % 2", "-ivec2(a, b) % 2"] {
            let out = rewrite_modulo_typed(expr, &HashSet::new(), &HashMap::new());
            assert!(out.contains('%'), "{expr} -> {out}");
            assert!(!out.contains("mod("), "{expr} -> {out}");
        }
        // (10) Bare-keyword and brace-preceded uniform starters join.
        assert!(unterminated_uniform_start("uniform"));
        assert!(unterminated_uniform_start("highp uniform"));
        assert!(unterminated_uniform_start("void m(){} uniform vec4 g_A,"));
        assert!(unterminated_uniform_start("uniform vec4 g_A,"));
        assert!(unterminated_uniform_start(
            "float g = 1.0; uniform vec4 g_A,"
        ));
        assert!(!unterminated_uniform_start("uniform vec4 g_A;"));
        assert!(!unterminated_uniform_start("void m(){} float x;"));
        assert!(!unterminated_uniform_start("float x = 1.0;"));
    }

    #[test]
    fn round29_linked_varying_same_line_bom_and_commented_main() {
        // (6) A frag vec4 varying with a same-line tail (`; void
        // main(){}`) tokenizes at the `;`, and the vert vec2 upgrade
        // preserves the tail statement verbatim.
        let out = apply_linked_varying_compatibility(
            "varying vec2 v_X; void main() { v_X = uv; }\n",
            "varying vec4 v_X; void main() {}\n",
        );
        assert!(out.contains("varying vec4 v_X;"), "{out}");
        assert!(out.contains("void main()"), "{out}");
        // (6) A declaration after a same-line statement is seen in
        // both stages (post-`;` segments), prefix kept verbatim.
        let out = apply_linked_varying_compatibility(
            "float g; varying vec2 v_X;\nvoid main() { v_X = uv; }\n",
            "float y; varying vec4 v_X;\nvoid main() {}\n",
        );
        assert!(out.contains("float g;"), "{out}");
        assert!(out.contains("varying vec4 v_X;"), "{out}");
        // (7) A leading BOM is stripped at shader entry.
        let vfs = truongpaper_we_formats::vfs::WeVirtualFileSystem::mount(
            std::env::temp_dir(),
            std::env::temp_dir().join("truongpaper-test-core"),
        );
        let out = prepare_shader_stage(
            &vfs,
            "\u{FEFF}void main() {}\n",
            WeShaderStage::Vertex,
            &HashMap::new(),
        )
        .expect("stage prepare");
        assert!(!out.contains('\u{FEFF}'), "{out}");
        assert!(out.contains("void main() {}"), "{out}");
        // (8) A commented-out `void main(){` is not the entry head:
        // the scalar-array init lands in the REAL main, after the
        // comment closes.
        let frag = "layout(location = 0) out vec4 out_FragColor;\n/* void main(){ */\nuniform float g_X[2];\nvoid main() { out_FragColor = vec4(g_X[0]); }\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("void main() { }\n", frag);
        let init_at = f450.find("we_i").expect("array init injected");
        let comment_end = f450.find("*/").expect("comment preserved");
        assert!(init_at > comment_end, "init inside comment: {f450}");
    }

    #[test]
    fn round30_array_elem_widths_linked_varying_bom_and_main_comments() {
        // (4) Array-element widths survive layout/static/brace-less
        // declaration shapes: `arr[i] * v_TexCoord` must not splice
        // `.xy` beside the vec4 element.
        for decl in [
            "layout(location = 0) uniform vec4 arr[4];\n",
            "static vec4 arr[4];\n",
            "uniform vec4 arr[4];\n",
        ] {
            let elems = declared_array_element_widths(decl);
            assert_eq!(elems.get("arr"), Some(&(1, 4)), "{decl}");
            let out = apply_fragment_texcoord_compatibility(&format!(
                "varying vec4 v_TexCoord;\n{decl}void main() {{ vec4 c = arr[i] * v_TexCoord; }}\n"
            ));
            assert!(!out.contains("v_TexCoord.xy"), "{decl} -> {out}");
            assert!(out.contains("arr[i] * v_TexCoord"), "{decl} -> {out}");
        }
        let elems = declared_array_element_widths("void m() { if (c) vec4 arr[4]; }\n");
        assert_eq!(elems.get("arr"), Some(&(1, 4)), "brace-less array decl");
        // Right-operand array element likewise reads its element width.
        let out = apply_fragment_texcoord_compatibility(
            "varying vec4 v_TexCoord;\nlayout(location = 0) uniform vec4 arr[4];\nvoid main() { vec4 c = v_TexCoord * arr[i]; }\n",
        );
        assert!(!out.contains("v_TexCoord.xy"), "{out}");
        // (5) One-line frag/vert declarations (no spaces around the
        // tail) upgrade, and a wrapped grouped declaration after a
        // same-line statement joins (continuation not orphaned).
        let out = apply_linked_varying_compatibility(
            "varying vec2 v_X;void main(){}\n",
            "varying vec4 v_X;void main(){}\n",
        );
        assert!(out.contains("varying vec4 v_X;"), "{out}");
        let out = apply_linked_varying_compatibility(
            "float g; varying vec2 v_X,\n v_Y;\nvoid main() { v_X = uv; v_Y = uv; }\n",
            "float y; varying vec4 v_X,\n v_Y;\nvoid main() {}\n",
        );
        assert!(out.contains("varying vec4 v_X;"), "{out}");
        assert!(out.contains("varying vec4 v_Y;"), "{out}");
        // (6) Repeated leading BOMs strip at stage entry.
        let vfs = truongpaper_we_formats::vfs::WeVirtualFileSystem::mount(
            std::env::temp_dir(),
            std::env::temp_dir().join("truongpaper-test-core"),
        );
        let out = prepare_shader_stage(
            &vfs,
            "\u{FEFF}\u{FEFF}void main() {}\n",
            WeShaderStage::Vertex,
            &HashMap::new(),
        )
        .expect("stage prepare");
        assert!(!out.contains('\u{FEFF}'), "{out}");
        // (7) Main-head detection is comment-aware in all forms: a
        // multi-line block comment containing a fake head, comments
        // between the head tokens, and a trailing comment brace.
        let frag = "layout(location = 0) out vec4 out_FragColor;\n/*\nvoid main(){\n*/\nuniform float g_X[2];\nvoid main() { out_FragColor = vec4(g_X[0]); }\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("void main() { }\n", frag);
        let real_main = f450.rfind("void main").expect("real main");
        let init_at = f450.find("we_i").expect("array init injected");
        assert!(init_at > real_main, "init not in real main: {f450}");
        let frag = "layout(location = 0) out vec4 out_FragColor;\nuniform float g_X[2];\nvoid /*x*/ main /*y*/ () { out_FragColor = vec4(g_X[0]); }\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("void main() { }\n", frag);
        assert!(f450.contains("we_i"), "comment-split head: {f450}");
        let frag = "layout(location = 0) out vec4 out_FragColor;\nuniform float g_X[2];\nvoid main() /* { */ { out_FragColor = vec4(g_X[0]); }\n";
        let (_, f450, _, _) = upgrade_to_naga_glsl450("void main() { }\n", frag);
        let comment_end = f450.find("*/").expect("comment preserved");
        let init_at = f450.find("we_i").expect("array init injected");
        assert!(
            init_at > comment_end,
            "init inside trailing comment: {f450}"
        );
    }

    #[test]
    fn round31_interp_qualifiers_segment_scans_and_modulo_comments() {
        // (1) Interpolation qualifiers survive the 450 conversion.
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(
            "noperspective varying vec2 v_N;\nsample varying float v_S;\nvoid main() {}\n",
            "centroid varying vec2 v_N;\nvarying float v_S;\nvoid main() {}\n",
        );
        assert!(
            v450.contains("layout(location = 0) noperspective out vec2 v_N;"),
            "{v450}"
        );
        assert!(
            v450.contains("layout(location = 1) sample out float v_S;"),
            "{v450}"
        );
        assert!(
            f450.contains("layout(location = 0) centroid in vec2 v_N;"),
            "{f450}"
        );
        // (2) Wide texcoord declared after a same-line statement counts.
        let out = apply_fragment_texcoord_compatibility(
            "float g; varying vec4 v_TexCoord;\nvoid main() { vec4 c = v_TexCoord + CAST2(1.0); }\n",
        );
        assert!(out.contains("v_TexCoord.xy + CAST2("), "{out}");
        // (3) Attribute after a same-line statement reflects a location.
        let decls = attribute_declarations(
            "attribute vec4 a_P;\nfloat g; attribute vec3 a_N;\nvoid m() {} attribute vec2 a_T;\nvoid main() {}\n",
        );
        assert_eq!(
            decls,
            vec![
                (0, "vec4".to_string(), "a_P".to_string()),
                (1, "vec3".to_string(), "a_N".to_string()),
                (2, "vec2".to_string(), "a_T".to_string()),
            ],
            "{decls:?}"
        );
        // (3b) Wrapped same-line attribute joins its continuation.
        let decls = attribute_declarations("float g; attribute vec4 a_P,\n a_T;\nvoid main() {}\n");
        assert_eq!(decls.len(), 2, "{decls:?}");
        assert_eq!(decls[1].2, "a_T", "{decls:?}");
        // (4) A `%` inside a block comment, and a comment before the
        // right operand, do not stop the modulo rewrite.
        let out = rewrite_modulo_typed_dims(
            "vec2 a = x /* % */ % y;",
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert!(out.contains("mod("), "commented % blocked rewrite: {out}");
        assert!(out.contains("/* % */"), "comment lost: {out}");
        let out = rewrite_modulo_typed_dims(
            "vec2 a = x % /* note */ y;",
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert!(out.contains("mod("), "comment RHS blocked rewrite: {out}");
    }

    #[test]
    fn round32_preprocessor_exponent_attribute_comments_and_caps() {
        // (1) Exponent sign only for digit-start numeric tokens: an
        // identifier ending digit+`e` is not a numeric literal.
        assert_eq!(left_operand_start("a1e-3"), 4);
        assert_eq!(left_operand_start("value1e-3"), 8);
        assert_eq!(left_operand_start("1e-3"), 0);
        assert_eq!(left_operand_start("1.5e-3"), 0);
        assert_eq!(left_operand_start(".5e-3"), 0);
        // (2) Attribute between two `}`s: reflection and the 450
        // rewrite both parse the segment after the FIRST `}`.
        let decls = attribute_declarations("void m(){} attribute vec4 a_P; void main(){}\n");
        assert_eq!(
            decls,
            vec![(0, "vec4".to_string(), "a_P".to_string())],
            "{decls:?}"
        );
        let (v450, _, _, _) = upgrade_to_naga_glsl450(
            "void m(){} attribute vec4 a_P; void main(){}\n",
            "void main() {}\n",
        );
        assert!(v450.contains("layout(location = 0) in vec4 a_P;"), "{v450}");
        assert!(!v450.contains("attribute"), "{v450}");
        // (3) A `;` inside a block comment does not end the statement.
        let mut widths: HashMap<String, usize> = HashMap::new();
        widths.insert("uv".to_string(), 2);
        widths.insert("w".to_string(), 2);
        let out = rewrite_linked_assignments(
            "v_X = uv /* ; */ + w;",
            &["v_X".to_string()],
            &widths,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert!(out.contains("vec4(uv /* ; */ + w, 0.0, 1.0)"), "{out}");
        // (4) texture2D/tex2D/tex2DLod are sample calls too.
        assert_eq!(
            inside_sample_call("x = texture2D(s, uv").as_deref(),
            Some("texture2D")
        );
        assert_eq!(
            inside_sample_call("x = tex2D(s, uv").as_deref(),
            Some("tex2D")
        );
        assert_eq!(
            inside_sample_call("x = tex2DLod(s, uv, 0.0,").as_deref(),
            Some("tex2DLod")
        );
        // (5) Block-commented declarations do not register (all twins).
        let widths = declared_function_return_widths(
            "/* vec4 fake() {} */\nvec3 real() { return vec3(0.0); }\n",
        );
        assert_eq!(widths.get("real"), Some(&3), "{widths:?}");
        assert!(!widths.contains_key("fake"), "{widths:?}");
        let params =
            declared_function_param_widths("/* float fake(vec4 c); */ float real(float x);\n");
        assert_eq!(params.get("real"), Some(&vec![vec![1]]), "{params:?}");
        assert!(!params.contains_key("fake"), "{params:?}");
        let ranges = function_return_ranges(
            "/* vec4 fake() { return vec4(0.0); } */\nfloat real() { return 1.0; }\n",
        );
        assert_eq!(ranges.len(), 1, "{ranges:?}");
        assert_eq!(ranges[0].4, "float", "{ranges:?}");
        // (6) Trailing block comment opener is found by forward scan:
        // an inner `/*` does not split the comment, and a `/*` inside
        // a line comment is not an opener.
        let (code, comments) = strip_trailing_block_comments("a /* outer /* inner */");
        assert_eq!(code, "a");
        assert_eq!(comments, "/* outer /* inner */");
        let (code, comments) = strip_trailing_block_comments("a /*c1*/ /*c2*/");
        assert_eq!(code, "a");
        assert_eq!(comments, "/*c1*/ /*c2*/");
        let (code, comments) = strip_trailing_block_comments("a // x /* y */");
        assert_eq!(code, "a // x /* y */");
        assert_eq!(comments, "");
        // (7) An oversized ordinary final line fails the cap instead
        // of returning Ok past it.
        let dir =
            std::env::temp_dir().join(format!("truongpaper-round32-cap-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let vfs =
            truongpaper_we_formats::vfs::WeVirtualFileSystem::mount(dir.clone(), dir.join("core"));
        let big = "x".repeat(MAX_EXPANDED_SHADER_BYTES + 1);
        let result = expand_includes(&vfs, &big);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(result.is_err(), "oversized final line must fail closed");
    }

    #[test]
    fn round40_masked_scans_directive_resume_and_proj_exemptions() {
        // (3) Commented defines/undefs never replace real ones.
        let d = collect_int_defines(&["#define N 3\n/* #undef N */\n// #define N 9\n"]);
        assert_eq!(d.get("N"), Some(&3), "{d:?}");
        let d = collect_int_defines(&["#define N 3\n/*\n#undef N\n*/\n"]);
        assert_eq!(d.get("N"), Some(&3), "{d:?}");
        // (2) A sampler inside a multi-line block comment never hoists;
        // the real one after it does, exactly once.
        let src =
            "/*\nuniform sampler2D g_Fake;\n*/\nuniform sampler2D g_Real;\n#include \"x.h\"\n";
        let hoisted = hoist_sampler_declarations(src);
        assert_eq!(hoisted.matches("g_Fake").count(), 1, "{hoisted}");
        assert!(
            hoisted.find("g_Real").unwrap() < hoisted.find("#include").unwrap(),
            "{hoisted}"
        );
        assert_eq!(hoisted.matches("g_Real").count(), 1, "{hoisted}");
        // (4) A combo whose sampler line sits in a block comment (or a
        // `// [COMBO]` inside one) never activates.
        let combos = shader_combos(
            &["/* uniform sampler2D g_Texture0; */ // {\"combo\": \"PHANTOM\"}\n/*\n// [COMBO] {\"combo\": \"PH2\", \"default\": 1}\n*/\n"],
            &HashMap::new(),
            None,
            &[true, false, false, false, false, false, false, false],
        );
        assert!(!combos.contains_key("PHANTOM"), "{combos:?}");
        assert!(!combos.contains_key("PH2"), "{combos:?}");
        // (5) Wrapped joins break at directive lines and resume after
        // them: post-directive declarators collect in both join paths,
        // and the 450 rewrite emits locations for both sides without
        // duplicating the pre-directive declarator.
        let joined = joined_uniform_lines("uniform vec4 g_A,\n#define FOO 1\ng_B;\n");
        assert!(
            joined
                .iter()
                .any(|l| l.contains("g_A") && l.contains("g_B")),
            "{joined:?}"
        );
        let (_, frag, _, _) = upgrade_to_naga_glsl450(
            "varying vec4 v_X;\n",
            "varying vec4 v_A,\n#define FOO 1\nv_B;\n",
        );
        assert_eq!(frag.matches("v_A;").count(), 1, "{frag}");
        assert!(frag.contains("v_B;"), "{frag}");
        // (1) Midline declarations: block-comment-led converts, a
        // declaration inside a block comment after a `;` does not.
        let (_, frag, _, _) = upgrade_to_naga_glsl450(
            "varying vec4 v_X;\n",
            "float g; /*c*/ varying vec4 v_M;\nfloat h; /* varying vec4 v_P; */\n",
        );
        assert!(frag.contains("in vec4 v_M;"), "{frag}");
        assert!(!frag.contains("in vec4 v_P"), "{frag}");
        // (7) textureProjLod / tex2DProj are projected: no `.xy` truncation.
        let out = truncate_arithmetic_texcoord(
            "varying vec4 v_TexCoord;\nvec4 a = textureProjLod(t, v_TexCoord, 0.0);\nvec4 b = tex2DProj(t, v_TexCoord);\n",
        );
        assert!(out.contains("textureProjLod(t, v_TexCoord, 0.0)"), "{out}");
        assert!(out.contains("tex2DProj(t, v_TexCoord)"), "{out}");
        // (8) Struct fields are not variables in declared widths.
        let widths = declared_vector_widths("struct S { vec4 v; };\nvec2 v;\n");
        assert_eq!(widths.get("v"), Some(&2), "{widths:?}");
    }

    #[test]
    fn round41_struct_exclusions_directive_joins_and_commented_include() {
        // (1) Struct-body exclusion in the sibling declared-* scans:
        // a field must not record (or conflict-cancel) a real variable.
        assert_eq!(
            declared_array_names("struct S { vec4 v; };\nvec4 v[4];\n").get("v"),
            Some(&1)
        );
        assert_eq!(
            declared_array_element_widths("struct S { vec4 v; };\nvec4 v[2];\n").get("v"),
            Some(&(1, 4))
        );
        assert!(declared_integer_names("struct S { float v; };\nint v;\n").contains("v"));
        assert_eq!(
            declared_scalar_types("struct S { vec2 c; };\nvec4 c;\n")
                .get("c")
                .map(|s| s.as_str()),
            Some("vec4")
        );
        // (3) A commented-out #include is not expanded.
        let dir = std::env::temp_dir().join(format!(
            "truongpaper-round41-include-{}",
            std::process::id()
        ));
        let shaders = dir.join("shaders");
        std::fs::create_dir_all(&shaders).unwrap();
        std::fs::create_dir_all(dir.join("core")).unwrap();
        std::fs::write(shaders.join("h.h"), "INCLUDED_MARKER\n").unwrap();
        let vfs =
            truongpaper_we_formats::vfs::WeVirtualFileSystem::mount(dir.clone(), dir.join("core"));
        let out = expand_includes(&vfs, "/*\n#include \"h.h\"\n*/\n#include \"h.h\"\n").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            out.matches("INCLUDED_MARKER").count(),
            1,
            "commented include must not expand: {out}"
        );
        assert!(out.contains("#include \"h.h\""), "{out}");
        // (4) Attribute reflection breaks at directives and resumes.
        let decls = attribute_declarations("attribute vec4 a_P,\n#define FOO 1\na_T;\n");
        assert_eq!(decls.len(), 2, "{decls:?}");
        assert_eq!(decls[0], (0, "vec4".to_string(), "a_P".to_string()));
        assert_eq!(decls[1], (1, "vec4".to_string(), "a_T".to_string()));
        let decls = attribute_declarations("attribute vec4 a_P,\n#ifdef X\n#endif\na_T;\n");
        assert_eq!(decls.len(), 2, "{decls:?}");
        assert_eq!(decls[1].0, 1, "{decls:?}");
        // (5) Conditional/post-endif uniform declarators collect.
        let joined =
            joined_uniform_lines("uniform vec4 g_A,\n#ifdef X\ng_B,\n#else\ng_C,\n#endif\ng_D;\n");
        for name in ["g_B", "g_C", "g_D"] {
            assert!(
                joined
                    .iter()
                    .any(|l| l.contains("uniform") && l.contains(name)),
                "{name} missing in {joined:?}"
            );
        }
        let meta_src = "uniform float g_A, // {\"default\": 1}\n#ifdef X\ng_B,\n#endif\ng_C;\n";
        let names: Vec<String> = parse_uniform_comment_metadata(meta_src)
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert!(names.iter().any(|n| n == "g_B"), "{names:?}");
        assert!(names.iter().any(|n| n == "g_C"), "{names:?}");
        // (6) Varying joins break at directives and resume.
        let joined = joined_varying_decl_lines("varying vec4 v_A,\n#define FOO 1\nv_B;\n");
        assert!(
            joined
                .iter()
                .any(|l| l.contains("v_A") && l.contains("v_B")),
            "{joined:?}"
        );
        let joined = joined_varying_decl_lines("varying vec4 v_A,\n#ifdef X\nv_B,\n#endif\nv_C;\n");
        for name in ["v_B", "v_C"] {
            assert!(
                joined
                    .iter()
                    .any(|l| l.contains("varying") && l.contains(name)),
                "{name} missing in {joined:?}"
            );
        }
        // (7) Global const ints break at directives and resume.
        let (consts, _) = collect_global_const_ints(
            &["const int A = 1,\n#define FOO 1\nB = 2;\n"],
            &HashMap::new(),
        );
        assert_eq!(consts.get("A"), Some(&1), "{consts:?}");
        assert_eq!(consts.get("B"), Some(&2), "{consts:?}");
        // (2) 450 rewrite directive tracking on the MASKED line: a
        // commented-out #define must not activate its #ifdef branch.
        let (_, frag, _, _) = upgrade_to_naga_glsl450(
            "varying vec4 v_X;\n",
            "/*\n#define TP99 1\n*/\nvarying vec4 v_A;\n#ifdef TP99\nvarying vec4 v_B;\n#endif\n",
        );
        assert_eq!(frag.matches("layout(location").count(), 1, "{frag}");
    }

    #[test]
    fn round48_preproc_cond_compounds_and_modulo_call_widths() {
        // (1) Comparisons/compounds with defined/names/literals.
        let defined: HashSet<String> = ["FLAG".to_string(), "ON".to_string()].into_iter().collect();
        let ints: HashMap<String, i64> = [("VERSION".to_string(), 450i64), ("N".to_string(), 3)]
            .into_iter()
            .collect();
        let ev = |s: &str| simple_preproc_cond(s, &defined, &ints);
        assert_eq!(ev("VERSION >= 450"), Some(true));
        assert_eq!(ev("VERSION < 450"), Some(false));
        assert_eq!(ev("VERSION == 450"), Some(true));
        assert_eq!(ev("VERSION != 450"), Some(false));
        assert_eq!(ev("N > 1 && N < 5"), Some(true));
        assert_eq!(ev("N > 1 && N < 3"), Some(false));
        assert_eq!(ev("defined(FLAG)"), Some(true));
        assert_eq!(ev("defined(MISSING)"), Some(false));
        assert_eq!(ev("!defined(MISSING) && VERSION == 450"), Some(true));
        assert_eq!(ev("defined FLAG || MISSING == 1"), Some(true));
        assert_eq!(ev("!(N == 3)"), Some(false));
        assert_eq!(ev("ON"), Some(true));
        assert_eq!(ev("ON == 1"), Some(true));
        // Short-circuits decide despite an unknown operand.
        assert_eq!(ev("0 && UNKNOWN"), Some(false));
        assert_eq!(ev("1 || UNKNOWN"), Some(true));
        // Unknown names stay undecidable (treated active downstream).
        assert_eq!(ev("UNKNOWN"), None);
        assert_eq!(ev("UNKNOWN == 1"), None);
        assert_eq!(ev("UNKNOWN && 1"), None);
        // (2) Modulo call widths: user fn returns and sampling calls.
        let mut fn_returns: HashMap<String, usize> = HashMap::new();
        fn_returns.insert("wide".to_string(), 4);
        fn_returns.insert("pair".to_string(), 2);
        let out = rewrite_modulo_typed_dims_fn(
            "wide(x) % 2.0",
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            &fn_returns,
        );
        assert_eq!(out, "mod(wide(x), vec4(float(2.0)))", "{out}");
        let out = rewrite_modulo_typed_dims_fn(
            "texture(t, uv) % 2.0",
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            &fn_returns,
        );
        assert_eq!(out, "mod(texture(t, uv), vec4(float(2.0)))", "{out}");
        let widths: HashMap<String, usize> = [("v".to_string(), 2usize)].into_iter().collect();
        let out = rewrite_modulo_typed_dims_fn(
            "v % pair(x)",
            &HashSet::new(),
            &widths,
            &HashMap::new(),
            &fn_returns,
        );
        assert_eq!(out, "mod(v, pair(x))", "{out}");
        // (3) Offset/fetch/gather sampling spellings: width 4 in the
        // texcoord neighbour analysis and sample-call stacks.
        assert_eq!(texcoord_ctor_width("textureOffset"), Some(4));
        assert_eq!(texcoord_ctor_width("textureLodOffset"), Some(4));
        assert_eq!(texcoord_ctor_width("textureProjOffset"), Some(4));
        assert_eq!(texcoord_ctor_width("texelFetch"), Some(4));
        assert_eq!(texcoord_ctor_width("texelFetchOffset"), Some(4));
        assert_eq!(texcoord_ctor_width("textureGather"), Some(4));
        assert_eq!(texcoord_ctor_width("textureGatherOffset"), Some(4));
        assert_eq!(
            inside_sample_call("x = textureOffset(t, uv, ivec2(0),").as_deref(),
            Some("textureOffset")
        );
        assert_eq!(
            inside_sample_call("x = texelFetch(t, ivec2(0), 0,").as_deref(),
            Some("texelFetch")
        );
        // A wide texcoord beside a textureOffset result must not
        // truncate (neighbour width 4), and a bare texcoord arg to
        // textureProjOffset keeps its projected vec4.
        let frag = "varying vec4 v_TexCoord;\nvec4 c = v_TexCoord * textureOffset(t, uv, ivec2(1));\nvec4 d = textureProjOffset(t, v_TexCoord, ivec2(1));\nvec4 e = textureOffset(t, v_TexCoord, ivec2(1));\n";
        let out = apply_fragment_texcoord_compatibility(frag);
        assert!(out.contains("v_TexCoord * textureOffset"), "{out}");
        assert!(out.contains("textureProjOffset(t, v_TexCoord,"), "{out}");
        assert!(out.contains("textureOffset(t, v_TexCoord.xy,"), "{out}");
        // (4) collect_global_const_ints: a `//` inside a block comment
        // is not a line comment (the const after it still collects).
        let (consts, _) = collect_global_const_ints(
            &["/* // */ const int A = 1;\nconst int B = /* // */ 2;\n// const int C = 3;\nconst int D = 4; // note\n"],
            &HashMap::new(),
        );
        assert_eq!(consts.get("A"), Some(&1), "{consts:?}");
        assert_eq!(consts.get("B"), Some(&2), "{consts:?}");
        assert!(!consts.contains_key("C"), "{consts:?}");
        assert_eq!(consts.get("D"), Some(&4), "{consts:?}");
        // (5) Linked varying on the closing line of a multi-line block
        // comment upgrades (whole-source masked vertex scan), and the
        // `*/` closing the comment survives as its own prefix line.
        let vert = "/*\n*/ varying vec2 v_X;\nvoid main() { v_X = vec2(1.0); }\n";
        let frag = "varying vec4 v_X;\nvoid main() {}\n";
        let out = apply_linked_varying_compatibility(vert, frag);
        assert!(out.contains("*/"), "comment close dropped: {out}");
        assert!(out.contains("varying vec4 v_X;"), "{out}");
        assert!(out.contains("v_X = vec4(vec2(1.0), 0.0, 1.0);"), "{out}");
        // (6) Directive-wrapped grouped sampler hoists whole (with its
        // conditional lines) above the include.
        let src = "#include \"hdr.h\"\nuniform sampler2D g_A,\n#if X\ng_B,\n#else\ng_C,\n#endif\ng_D;\nvoid main() {}\n";
        let out = hoist_sampler_declarations(src);
        let include_at = out.find("#include").expect("include");
        for name in ["g_B,", "g_C,", "g_D;"] {
            assert!(
                out.find(name).expect(name) < include_at,
                "{name} not hoisted: {out}"
            );
        }
        assert!(out.contains("#if X"), "{out}");
        assert!(out.contains("#endif"), "{out}");
        // (7) Uniform metadata: a `//` inside a block comment before
        // the declaration does not become the metadata split.
        let meta = parse_uniform_comment_metadata(
            "/* // not metadata */ uniform float g_A; // {\"default\": 2.5}\nuniform float g_B; /* // */ // {\"default\": 1.0}\n",
        );
        let get = |n: &str| meta.iter().find(|m| m.name == n).map(|m| m.default.clone());
        assert_eq!(get("g_A"), Some(Some(Value::parse("2.5").unwrap())));
        assert_eq!(get("g_B"), Some(Some(Value::parse("1.0").unwrap())));
    }
}

#[cfg(test)]
mod round52_tests {
    use super::*;

    #[test]
    fn round52_sampler_chunk_terminated_plus_wrapped_and_decl_scan_boundary() {
        // Terminated first sampler + wrapped second on the same line:
        // the chunk branch hoists the continuation with the block.
        let src = "#include \"hdr.h\"\nuniform sampler2D g_A; uniform sampler2D g_B,\ng_C;\nvoid main() {}\n";
        let out = hoist_sampler_declarations(src);
        let include_at = out.find("#include").expect("include");
        for name in ["g_A;", "g_B,", "g_C;"] {
            assert!(
                out.find(name).expect(name) < include_at,
                "{name} not hoisted: {out}"
            );
        }
        // Declarator scan stops at the statement boundary.
        assert_eq!(
            sampler2d_declarator_names("uniform sampler2D g_A; uniform sampler2D g_B;"),
            Some(vec!["g_A".to_string()])
        );
    }

    #[test]
    fn round52_wrapped_starter_layout_after_qualifier_and_static_const() {
        assert!(wrapped_decl_starter(
            "flat layout(location = 0) in vec4 v",
            &["in"]
        ));
        assert!(wrapped_decl_starter("static const int A", &["const"]));
        assert!(wrapped_decl_starter("static", &["const"]));
        let (consts, _) =
            collect_global_const_ints(&["static const int A = 1,\nB = 2;\n"], &HashMap::new());
        assert_eq!(consts.get("A"), Some(&1), "{consts:?}");
        assert_eq!(consts.get("B"), Some(&2), "{consts:?}");
    }

    #[test]
    fn round52_widening_rhs_skips_block_comments() {
        let empty: HashMap<String, usize> = HashMap::new();
        assert_eq!(
            widening_rhs_width("/*cx*/ vec3(x)", "v", &empty, &empty, &empty),
            Some(3)
        );
        assert_eq!(
            widening_rhs_width("vec3(/*cx*/ x) /*tail*/", "v", &empty, &empty, &empty),
            Some(3)
        );
    }

    #[test]
    fn round52_integer_typed_excludes_nested_cast_interiors() {
        let ints: HashSet<String> = ["i".to_string()].into_iter().collect();
        assert!(operand_is_integer_typed("int(f) + i", &ints));
        assert!(operand_is_integer_typed("i + int(f)", &ints));
        assert!(!operand_is_integer_typed("f + int(f)", &ints));
    }

    #[test]
    fn round52_resumed_decl_prefix_trailing_space() {
        assert_eq!(resumed_decl_prefix("uniform"), Some("uniform ".to_string()));
        assert_eq!(resumed_decl_prefix("flat"), Some("flat ".to_string()));
        assert_eq!(
            resumed_decl_prefix("float g; uniform"),
            Some("float g; uniform ".to_string())
        );
    }
}

#[cfg(test)]
mod round54_tests {
    use super::*;

    #[test]
    fn round54_texcoord_width_whole_token_numeric() {
        // Identifier ending in a digit reads its declared width, not
        // scalar 1; a numeric literal still reads scalar.
        let widths: HashMap<String, usize> = [("uv1".to_string(), 2usize)].into_iter().collect();
        let empty: HashMap<String, usize> = HashMap::new();
        let no_elems: HashMap<String, (usize, usize)> = HashMap::new();
        assert_eq!(
            texcoord_left_operand_width("uv1", &widths, &empty, &no_elems),
            Some(2)
        );
        assert_eq!(
            texcoord_left_operand_width("2", &widths, &empty, &no_elems),
            Some(1)
        );
        assert_eq!(
            texcoord_left_operand_width("0.5", &widths, &empty, &no_elems),
            Some(1)
        );
        assert_eq!(
            texcoord_left_operand_width("1e3", &widths, &empty, &no_elems),
            Some(1)
        );
        // Unknown digit-ending identifier is unknown, not scalar.
        assert_eq!(
            texcoord_left_operand_width("other7", &widths, &empty, &no_elems),
            None
        );
    }

    #[test]
    fn round54_right_operand_unary_runs_and_hex_exponent() {
        // Multiple unary signs (with comments between) extract whole.
        assert!(right_operand_end("- -b") > 0);
        assert_eq!(&"- -b"[..right_operand_end("- -b")], "- -b");
        assert_eq!(&"% - -b"[2..2 + right_operand_end("- -b")], "- -b");
        assert_eq!(
            &"- /*c*/ + b"[..right_operand_end("- /*c*/ + b")],
            "- /*c*/ + b"
        );
        // Hex `e` is a digit, not an exponent marker: the operand
        // ends before the binary `+`.
        assert_eq!(&"0x1e+2"[..right_operand_end("0x1e+2")], "0x1e");
        // Decimal exponent signs stay inside the operand.
        assert_eq!(&"1e+3 + 4"[..right_operand_end("1e+3 + 4")], "1e+3");
        assert_eq!(&"1.5e-3x"[..right_operand_end("1.5e-3x")], "1.5e-3x");
    }

    #[test]
    fn round54_max_bracket_depth_masked() {
        // Brackets in comments/strings do not count.
        assert_eq!(max_bracket_depth("// ((((((((\na"), 0);
        assert_eq!(max_bracket_depth("/* {{{{{ */ a"), 0);
        assert_eq!(max_bracket_depth("\"((((\" a"), 0);
        assert_eq!(max_bracket_depth("a /* ( */ (b)"), 1);
        assert_eq!(
            max_bracket_depth(format!("{}x", "(".repeat(300)).as_str()),
            300
        );
        // A real deep nest still trips the guard.
        assert!(max_bracket_depth(&"(".repeat(300)) > MAX_SHADER_NESTING);
    }

    #[test]
    fn round54_bool_arrays_pack_uvec4_backed() {
        let vert =
            "uniform bool g_B[4];\nuniform bvec2 g_V[3];\nuniform float g_F[2];\nvoid main() {}\n";
        let frag =
            "uniform bool g_B[4];\nuniform bvec2 g_V[3];\nuniform float g_F[2];\nvoid main() {}\n";
        let (v450, f450, _, _) = upgrade_to_naga_glsl450(vert, frag);
        for out in [&v450, &f450] {
            assert!(out.contains("uvec4 g_B_WeArr[4];"), "{out}");
            assert!(out.contains("uvec4 g_V_WeArr[3];"), "{out}");
            assert!(out.contains("bool g_B[4];"), "{out}");
            assert!(out.contains("bvec2 g_V[3];"), "{out}");
            assert!(
                out.contains("g_B[we_i] = bool(g_B_WeArr[we_i].x);"),
                "{out}"
            );
            assert!(
                out.contains("g_V[we_i] = (g_V_WeArr[we_i].xy != uvec2(0u));"),
                "{out}"
            );
            assert!(out.contains("vec4 g_F_WeArr[2];"), "{out}");
        }
    }

    #[test]
    fn round55_scalar_bool_bvec_std140_packing() {
        // Scalar (non-array) bool/bvec uniforms pack u32-backed like
        // the arrays: a bare `bool`/`bvecN` field in the std140 block
        // is rejected by naga at every width. Layout is unchanged
        // (`uint`/`uvecN` sizes match the bool spellings).
        let src = "uniform bool g_Flag;\nuniform bvec3 g_V;\nuniform float g_X;\nvoid main() {}\n";
        let (v450, f450, fields, _) = upgrade_to_naga_glsl450(src, src);
        for out in [&v450, &f450] {
            let block_start = out.find("layout(std140").expect("ubo block");
            let block_end = out.find("};").expect("ubo block end");
            let block = &out[block_start..block_end];
            assert!(block.contains("uint g_Flag_WePack;"), "{block}");
            assert!(block.contains("uvec3 g_V_WePack;"), "{block}");
            assert!(!block.contains("bool g_Flag;"), "{block}");
            assert!(!block.contains("bvec3 g_V;"), "{block}");
            assert!(out.contains("bool g_Flag;"), "{out}");
            assert!(out.contains("bvec3 g_V;"), "{out}");
            assert!(out.contains("g_Flag = bool(g_Flag_WePack);"), "{out}");
            assert!(out.contains("g_V = (g_V_WePack != uvec3(0u));"), "{out}");
        }
        let off = |name: &str| {
            fields
                .iter()
                .find(|f| f.name == name)
                .map(|f| (f.byte_offset, f.byte_size))
        };
        assert_eq!(off("g_Flag"), Some((0, 4)), "{fields:?}");
        assert_eq!(off("g_X"), Some((28, 4)), "{fields:?}");
        assert_eq!(off("g_V"), Some((16, 12)), "{fields:?}");
    }

    #[test]
    fn round55_provably_dead_branches_in_collectors() {
        // `#if 0` branch contributes nothing; the `#else` value is
        // the only live one.
        let d = collect_int_defines(&["#if 0\n#define N 4\n#else\n#define N 8\n#endif\n"]);
        assert_eq!(d.get("N"), Some(&8), "{d:?}");
        // A definite `#undef` makes a later `#ifdef` provably false.
        let d = collect_int_defines(&[
            "#define X 1\n#undef X\n#ifdef X\n#define N 4\n#else\n#define N 8\n#endif\n",
        ]);
        assert_eq!(d.get("N"), Some(&8), "{d:?}");
        // A definitely-true branch replaces like depth 0.
        let d = collect_int_defines(&["#define N 2\n#if 1\n#define N 4\n#endif\n"]);
        assert_eq!(d.get("N"), Some(&4), "{d:?}");
        // Sequential int value decides `#if FLAG`.
        let d = collect_int_defines(&[
            "#define FLAG 0\n#if FLAG\n#define N 4\n#else\n#define N 8\n#endif\n",
        ]);
        assert_eq!(d.get("N"), Some(&8), "{d:?}");
        // A conditionally-defined macro makes a later `#ifdef`
        // unprovable: both branches collect and the name drops.
        let d = collect_int_defines(&[
            "#if UNKNOWN\n#define X 1\n#endif\n#ifdef X\n#define N 4\n#else\n#define N 8\n#endif\n",
        ]);
        assert!(!d.contains_key("N"), "{d:?}");
        // Global consts: the dead branch's value must not drag the
        // name into the branch-varying set.
        let (consts, varying) = collect_global_const_ints(
            &["#if 0\nconst int N = 4;\n#else\nconst int N = 8;\n#endif\n"],
            &HashMap::new(),
        );
        assert_eq!(consts.get("N"), Some(&8), "{consts:?} {varying:?}");
        assert!(!varying.contains("N"), "{varying:?}");
        // Unknown conditions still vary (never-mentioned macros may
        // be combo-defined outside this source).
        let (consts, varying) = collect_global_const_ints(
            &["#ifdef X\nconst int N = 4;\n#else\nconst int N = 8;\n#endif\n"],
            &HashMap::new(),
        );
        assert!(!consts.contains_key("N"), "{consts:?}");
        assert!(varying.contains("N"), "{varying:?}");
    }

    #[test]
    fn round55_texcoord_right_vec_index_scalarizes() {
        // Indexing a declared vec4 value on the RIGHT of an operator
        // reads scalar width (mirroring the left-operand scan):
        // `v_TexCoord * g_V[i]` must truncate for the scalar operand,
        // not keep vec4 width from the fallthrough.
        let widths: HashMap<String, usize> = [("g_V".to_string(), 4)].into_iter().collect();
        assert_eq!(
            texcoord_right_operand_width("g_V[0]", &widths, &HashMap::new(), &HashMap::new()),
            Some(1)
        );
        assert_eq!(
            texcoord_right_operand_width("g_V[i].x", &widths, &HashMap::new(), &HashMap::new()),
            Some(1)
        );
        // Array-of-vectors still reads its element width.
        let arr_src = "vec4 arr[4];\n";
        let arr_widths = declared_vector_widths(arr_src);
        let arr_elems = declared_array_element_widths(arr_src);
        assert_eq!(
            texcoord_right_operand_width("arr[i]", &arr_widths, &HashMap::new(), &arr_elems),
            Some(4)
        );
        assert_eq!(
            texcoord_right_operand_width("arr[i][j]", &arr_widths, &HashMap::new(), &arr_elems),
            Some(1)
        );
        // An unknown indexed name stays unknown (no invented scalar).
        assert_eq!(
            texcoord_right_operand_width("unknown[i]", &widths, &HashMap::new(), &HashMap::new()),
            None
        );
    }

    #[test]
    fn round55_left_operand_multi_sign_and_comment_skip() {
        // Repeated unary signs extend to the first sign, with or
        // without whitespace/comments between them and the operand.
        assert_eq!(left_operand_start("--x"), 0);
        assert_eq!(left_operand_start("-+x"), 0);
        assert_eq!(left_operand_start("- -x"), 0);
        assert_eq!(left_operand_start("- /*c*/ x"), 0);
        assert_eq!(left_operand_start("-/*c*/-x"), 0);
        // A comment before the first sign rides along inside the
        // operand span (nothing precedes the sign but the comment).
        assert_eq!(left_operand_start("/*c*/-x"), 0);
        // Unary sign after an operator extends; after an operand it
        // is binary and stays outside.
        assert_eq!(left_operand_start("a * -x"), 4);
        assert_eq!(left_operand_start("a -x"), 3);
        assert_eq!(left_operand_start("a /*c*/ -x"), 9);
        // The modulo rewrite wraps the whole signed operand.
        let out = rewrite_modulo_typed_dims(
            "vec2 a = - /*c*/ -x % y;",
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert!(out.contains("mod(float(- /*c*/ -x)"), "{out}");
    }

    #[test]
    fn round56_declared_scans_strip_directive_lines() {
        // A directive line ahead of a declaration must not glue onto
        // it (`#define` read as the type token dropped the decl).
        let widths = declared_vector_widths("#define N 2\nvec4 v_X;\nvec3 v_Y;\n");
        assert_eq!(widths.get("v_X"), Some(&4), "{widths:?}");
        assert_eq!(widths.get("v_Y"), Some(&3), "{widths:?}");
        let widths = declared_vector_widths("#ifdef FOO\nvec2 v_Z;\n#endif\n");
        assert_eq!(widths.get("v_Z"), Some(&2), "{widths:?}");
        // Backslash-continued directive lines strip whole.
        let joined = joined_declaration_code("#define BIG \\\nvec4 fake;\nvec2 real;\n");
        assert!(!joined.contains("fake"), "{joined}");
        assert!(joined.contains("real"), "{joined}");
        let types = declared_scalar_types("#define N 2\nvec4 v_X;\n");
        assert_eq!(
            types.get("v_X").map(String::as_str),
            Some("vec4"),
            "{types:?}"
        );
        let dims = declared_array_names("#define N 2\nvec4 v_A[3];\n");
        assert_eq!(dims.get("v_A"), Some(&1), "{dims:?}");
    }

    #[test]
    fn round56_linked_varying_vec3_to_vec4_and_vec2_to_vec3() {
        // vec3 (vert) -> vec4 (frag): one filler through vec4(…).
        let out = apply_linked_varying_compatibility(
            "varying vec3 v_X;\nvec3 pos3;\nvoid main() { v_X = pos3; }\n",
            "varying vec4 v_X;\n",
        );
        assert!(out.contains("varying vec4 v_X;"), "{out}");
        assert!(out.contains("v_X = vec4(pos3, 1.0);"), "{out}");
        // vec2 (vert) -> vec3 (frag): one filler through vec3(…),
        // compound assignment zero-fills.
        let out = apply_linked_varying_compatibility(
            "varying vec2 v_Y;\nvec2 pos2;\nvec2 uv2;\nvoid main() { v_Y = pos2; v_Y += uv2; }\n",
            "varying vec3 v_Y;\n",
        );
        assert!(out.contains("varying vec3 v_Y;"), "{out}");
        assert!(out.contains("v_Y = vec3(pos2, 1.0);"), "{out}");
        assert!(out.contains("v_Y += vec3(uv2, 0.0);"), "{out}");
        // Equal widths are not upgraded.
        let out = apply_linked_varying_compatibility(
            "varying vec3 v_Z;\nvoid main() { v_Z = pos3; }\n",
            "varying vec3 v_Z;\n",
        );
        assert!(out.contains("varying vec3 v_Z;"), "{out}");
        assert!(!out.contains("vec3(pos3"), "{out}");
        // Narrow binary operand widens to the vec3 target.
        let out = apply_linked_varying_compatibility(
            "varying vec2 v_W;\nvec2 uv;\nvoid main() { v_W = v_W + uv; }\n",
            "varying vec3 v_W;\n",
        );
        assert!(out.contains("v_W = v_W + vec3(uv, 0.0);"), "{out}");
    }

    #[test]
    fn round56_cond_activity_bare_name_after_undef() {
        // `#undef` makes a later bare-name `#if` provably false.
        let d = collect_int_defines(&[
            "#undef FLAG\n#if FLAG\n#define N 4\n#else\n#define N 8\n#endif\n",
        ]);
        assert_eq!(d.get("N"), Some(&8), "{d:?}");
        // …and `#if !FLAG` / `#if FLAG == 0` provably true.
        let d = collect_int_defines(&[
            "#undef FLAG\n#if !FLAG\n#define N 4\n#else\n#define N 8\n#endif\n",
        ]);
        assert_eq!(d.get("N"), Some(&4), "{d:?}");
        let d = collect_int_defines(&[
            "#undef FLAG\n#if FLAG == 0\n#define N 4\n#else\n#define N 8\n#endif\n",
        ]);
        assert_eq!(d.get("N"), Some(&4), "{d:?}");
    }

    #[test]
    fn round56_upgrade_uniform_collection_respects_dead_branches() {
        // The dead `#if 0` vec4 must not win the dedupe over the
        // live vec2 declaration of the same uniform.
        let src = "#if 0\nuniform vec4 g_X;\n#else\nuniform vec2 g_X;\n#endif\nvoid main() {}\n";
        let (_, _, fields, _) = upgrade_to_naga_glsl450(src, src);
        let f = fields.iter().find(|f| f.name == "g_X").expect("g_X field");
        assert_eq!(
            (f.glsl_type.as_str(), f.byte_size),
            ("vec2", 8),
            "{fields:?}"
        );
        // `#undef`-dead branch likewise (bare-name tri-state).
        let src = "#undef NOPE\n#if NOPE\nuniform vec4 g_Y;\n#else\nuniform float g_Y;\n#endif\nvoid main() {}\n";
        let (_, _, fields, _) = upgrade_to_naga_glsl450(src, src);
        let f = fields.iter().find(|f| f.name == "g_Y").expect("g_Y field");
        assert_eq!(
            (f.glsl_type.as_str(), f.byte_size),
            ("float", 4),
            "{fields:?}"
        );
    }

    #[test]
    fn round56_bool_matrix_std140_packing() {
        let src = "uniform bmat3 g_M;\nuniform bool2x3 g_N;\nuniform bmat2 g_A[3];\nuniform bool3x2 g_B[2];\nvoid main() {}\n";
        let (v450, f450, fields, _) = upgrade_to_naga_glsl450(src, src);
        for out in [&v450, &f450] {
            let block_start = out.find("layout(std140").expect("ubo block");
            let block_end = out.find("};").expect("ubo block end");
            let block = &out[block_start..block_end];
            assert!(block.contains("umat3 g_M_WePack;"), "{block}");
            assert!(block.contains("umat2x3 g_N_WePack;"), "{block}");
            assert!(block.contains("umat2 g_A_WeArr[3];"), "{block}");
            assert!(block.contains("umat3x2 g_B_WeArr[2];"), "{block}");
            assert!(!block.contains("bmat3 g_M;"), "{block}");
            assert!(!block.contains("bmat2x3"), "{block}");
            assert!(out.contains("bmat3 g_M;"), "{out}");
            assert!(out.contains("bmat2x3 g_N;"), "{out}");
            assert!(out.contains("bmat2 g_A[3];"), "{out}");
            assert!(
                out.contains("g_M[0] = (g_M_WePack[0] != uvec3(0u));"),
                "{out}"
            );
            assert!(
                out.contains("g_N[1] = (g_N_WePack[1] != uvec3(0u));"),
                "{out}"
            );
            assert!(
                out.contains("g_A[we_i] = bmat2((g_A_WeArr[we_i][0] != uvec2(0u)), (g_A_WeArr[we_i][1] != uvec2(0u)));"),
                "{out}"
            );
        }
        // Layout unchanged: bmat3 = 3 cols x 12B = 36 -> stride 48? std140
        // matrix size is cols * round_up(rows*4,16) = 3*16=48.
        let off = |name: &str| {
            fields
                .iter()
                .find(|f| f.name == name)
                .map(|f| (f.byte_offset, f.byte_size))
        };
        assert_eq!(off("g_M"), Some((0, 48)), "{fields:?}");
        assert_eq!(off("g_A[3]"), Some((80, 96)), "{fields:?}");
    }
}
