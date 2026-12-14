//! Puppet attachment points (`MDAT` section of a `.mdl`).
//!
//! An object whose parent is a puppet image can name one of the parent's attachment points
//! (`"attachment": "head"`). Its `origin` is then measured from that point instead of from the
//! parent's centre (3463520581 hangs Asuna's hair off the `head` attachment of her body).
//!
//! `MDAT0001` layout: version string, `u32` end offset, `u16` count, then per attachment a `u16`
//! bone index, a null-terminated name and a 4x4 float matrix relative to that bone's bind pose.
//! The point lives in the puppet's mesh space: centred on the layer, y up, the same space as the
//! layer's local coordinates.

use glam::{Mat4, Vec3, Vec4};

use crate::puppet::PuppetBone;

#[derive(Debug, Clone, PartialEq)]
pub struct PuppetAttachment {
    pub name: String,
    pub bone: usize,
    /// Transform relative to the bone.
    pub local: Mat4,
}

/// Parses the `MDAT` section of a `.mdl` file. Missing or truncated data gives an empty list.
///
/// Every exact `MDAT0001\0` candidate is validated (structured
/// header, sane section-end offset, a first entry that actually
/// parses) and later candidates are tried when one fails: a false
/// tag inside material/mesh bytes must not shadow the real section
/// (attachments then fell back to the parent centre). Only the exact
/// `MDAT0001` tag WE writes counts — other `MDATdddd` spellings are
/// not attachment sections.
pub fn parse_attachments(bytes: &[u8]) -> Vec<PuppetAttachment> {
    let mut from = 0usize;
    // Bound the candidate retries: each validation is O(section) at
    // worst, so a tag-dense crafted buffer cannot re-walk it per hit.
    for _ in 0..128 {
        let Some(rel) = bytes[from..]
            .windows(8)
            .position(|w| w == b"MDAT0001".as_slice())
        else {
            return Vec::new();
        };
        let start = from + rel;
        from = start + 1;
        // The version string is NUL-terminated (`MDAT0001\0`).
        if bytes.get(start + 8) != Some(&0u8) {
            continue;
        }
        if let Some(out) = parse_mdat_at(bytes, start) {
            return out;
        }
    }
    Vec::new()
}

fn parse_mdat_at(bytes: &[u8], start: usize) -> Option<Vec<PuppetAttachment>> {
    let mut pos = start + 9 + 4;
    // The u32 after the version string is the section end offset as an absolute
    // file offset. Honour it as a bound so a bogus count cannot read into
    // whatever section follows. A zero value (some writers leave 0) falls
    // back to EOF only — it is not a section-relative offset. Any other
    // out-of-range value marks this candidate as bogus.
    let raw_end = bytes
        .get(start + 9..start + 13)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
        .unwrap_or(0);
    if raw_end != 0 && (raw_end <= pos || raw_end > bytes.len()) {
        return None;
    }
    let section_end = if raw_end > pos && raw_end <= bytes.len() {
        raw_end
    } else {
        bytes.len()
    };
    let take = |pos: &mut usize, n: usize| -> Option<&[u8]> {
        let s = bytes.get(*pos..(*pos).checked_add(n)?)?;
        if *pos + n > section_end {
            return None;
        }
        *pos += n;
        Some(s)
    };
    let u16_at = |pos: &mut usize| take(pos, 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let Some(count) = u16_at(&mut pos) else {
        return None;
    };
    if count == 0 {
        // An empty candidate is only valid when the section ends
        // exactly where the count was read (a sane end offset, or the
        // EOF fallback with the count at EOF) AND no later MDAT
        // candidate exists: a false tag inside other bytes can carry
        // a sane-looking end pointing right past its zero count, and
        // accepting it would shadow the real section behind it. A
        // genuine empty section at EOF (or before other sections)
        // has no later MDAT candidate and still validates empty.
        if section_end != pos {
            return None;
        }
        let later_mdat = bytes[pos..].windows(8).any(|w| w == b"MDAT0001".as_slice());
        return (!later_mdat).then(Vec::new);
    }
    // Sane count: a nonzero count needs at least one minimal entry
    // (67 section bytes: u16 bone + NUL-terminated name + 64-byte
    // matrix) inside the section. A count claiming MORE entries than
    // the section holds keeps the partial-read behaviour below
    // (entries read so far stand, bounded by the section end).
    if section_end.saturating_sub(pos) < 67 {
        return None;
    }
    // Candidate validation: the first entry must parse fully (bone,
    // a bounded name, a finite matrix); a false tag's random payload
    // does not. Later truncated/non-finite entries keep the old
    // partial-read behaviour (entries read so far stand).
    let mut out = Vec::new();
    for idx in 0..count {
        let truncate = |out: Vec<PuppetAttachment>| -> Option<Vec<PuppetAttachment>> {
            if idx == 0 {
                None
            } else {
                Some(out)
            }
        };
        let Some(bone) = u16_at(&mut pos) else {
            return truncate(out);
        };
        let Some(end) = bytes
            .get(pos..section_end)
            .and_then(|b| b.iter().position(|&c| c == 0))
        else {
            return truncate(out);
        };
        // The 256B name cap applies to EVERY entry: beyond it the read
        // stops (later entries keep the partial list; the first entry
        // failing the cap rejects the candidate via `truncate`).
        if end > 256 {
            return truncate(out);
        }
        if idx == 0 {
            // First-entry validation: a genuine first attachment has a
            // nonempty printable name (valid UTF-8, no controls) — a
            // false tag's random payload does not.
            let raw_name = &bytes[pos..pos + end];
            let valid = end > 0
                && std::str::from_utf8(raw_name).is_ok_and(|s| s.chars().all(|c| !c.is_control()));
            if !valid {
                return None;
            }
        }
        let name = String::from_utf8_lossy(&bytes[pos..pos + end]).into_owned();
        pos += end + 1;
        let Some(m) = take(&mut pos, 64) else {
            return truncate(out);
        };
        let mut cols = [0.0f32; 16];
        for (i, c) in m.chunks_exact(4).enumerate() {
            cols[i] = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        }
        if cols.iter().any(|v| !v.is_finite()) {
            if idx == 0 {
                return None;
            }
            continue;
        }
        if idx == 0 {
            // First-entry plausibility: a genuine attachment matrix is
            // a bone-relative transform with a full-rank linear part.
            // A false tag's finite garbage (zero/singular payload) has
            // a zero (or non-finite-overflow) 3x3 determinant — reject
            // the candidate so the scan continues to the real section
            // instead of shadowing it with a degenerate first entry.
            let det3 = (cols[0] as f64)
                * ((cols[5] as f64) * (cols[10] as f64) - (cols[6] as f64) * (cols[9] as f64))
                - (cols[4] as f64)
                    * ((cols[1] as f64) * (cols[10] as f64) - (cols[2] as f64) * (cols[9] as f64))
                + (cols[8] as f64)
                    * ((cols[1] as f64) * (cols[6] as f64) - (cols[2] as f64) * (cols[5] as f64));
            if !det3.is_finite() || det3 == 0.0 {
                return None;
            }
        }
        out.push(PuppetAttachment {
            name,
            bone: bone as usize,
            local: Mat4::from_cols_array(&cols),
        });
    }
    Some(out)
}

/// Bind world matrices (`world[i] = world[parent] * transform[i]`).
fn bind_worlds(bones: &[PuppetBone]) -> Vec<Mat4> {
    let mut world = vec![Mat4::IDENTITY; bones.len()];
    for (i, b) in bones.iter().enumerate() {
        let parent = b
            .parent
            .and_then(|p| world.get(p).copied())
            .unwrap_or(Mat4::IDENTITY);
        world[i] = parent * b.transform;
    }
    world
}

/// Attachment `name`'s point from per-bone world matrices (bind or posed).
fn attachment_point_from_worlds(
    world: &[Mat4],
    attachments: &[PuppetAttachment],
    name: &str,
) -> Option<Vec3> {
    let a = attachments.iter().find(|a| a.name == name)?;
    let bone = world.get(a.bone)?;
    let p4 = (*bone * a.local).w_axis;
    // Perspective divide: a projective bind/local matrix puts the point at w != 1, and
    // `truncate()` would silently drop that. A zero/non-finite w has no point: reject.
    if !p4.w.is_finite() || p4.w == 0.0 {
        return None;
    }
    let p = p4.truncate() / p4.w;
    p.is_finite().then_some(p)
}

/// Bind-pose position of attachment `name` in the puppet's layer-local space.
pub fn attachment_point(
    bones: &[PuppetBone],
    attachments: &[PuppetAttachment],
    name: &str,
) -> Option<Vec3> {
    let world = bind_worlds(bones);
    attachment_point_from_worlds(&world, attachments, name)
}

/// Whether the AFFINE part of `m` (the xyz of the first three axes
/// plus the w-axis xyz translation) is finite. The bottom row
/// (`x/y/z_axis.w`) and `w_axis.w` are projective terms the animators'
/// `safe_inverse` never reads — a projective or non-finite bottom row
/// must not condemn an otherwise well-conditioned affine bind.
fn affine_is_finite(m: &Mat4) -> bool {
    m.x_axis.truncate().is_finite()
        && m.y_axis.truncate().is_finite()
        && m.z_axis.truncate().is_finite()
        && m.w_axis.truncate().is_finite()
}

/// `m` with its bottom row replaced by `(0, 0, 0, 1)`: the affine
/// matrix `safe_inverse` inverts and the animators' skinning products
/// are built from. Recovery multiplies affine parts only, so a
/// projective/non-finite bottom row on either factor cannot poison
/// the recovered posed world (or its perspective divide downstream).
fn affine_part(m: &Mat4) -> Mat4 {
    Mat4::from_cols(
        Vec4::new(m.x_axis.x, m.x_axis.y, m.x_axis.z, 0.0),
        Vec4::new(m.y_axis.x, m.y_axis.y, m.y_axis.z, 0.0),
        Vec4::new(m.z_axis.x, m.z_axis.y, m.z_axis.z, 0.0),
        Vec4::new(m.w_axis.x, m.w_axis.y, m.w_axis.z, 1.0),
    )
}

/// Whether a bind world matrix is degenerate in the same sense the
/// puppet animators' `safe_inverse` falls back to identity: singular
/// (determinant tiny relative to the Hadamard bound, computed in f64),
/// non-finite (affine part — see `affine_is_finite`), or with a
/// non-finite inverse. Skinning matrices built against such a bind
/// are `posed * I` (the identity fallback), so recovering
/// `skinning * bind` would collapse the pose through the degenerate
/// bind (`posed * bind * local`) instead of preserving the finite
/// posed world.
fn bind_is_degenerate(m: &Mat4) -> bool {
    if !affine_is_finite(m) {
        return true;
    }
    let col = |c: glam::Vec4| (c.x as f64, c.y as f64, c.z as f64);
    let (ax, ay, az) = (col(m.x_axis), col(m.y_axis), col(m.z_axis));
    let det = ax.0 * (ay.1 * az.2 - ay.2 * az.1) - ax.1 * (ay.0 * az.2 - ay.2 * az.0)
        + ax.2 * (ay.0 * az.1 - ay.1 * az.0);
    let len = |c: (f64, f64, f64)| (c.0 * c.0 + c.1 * c.1 + c.2 * c.2).sqrt();
    let bound = len(ax) * len(ay) * len(az);
    if !det.is_finite() || !bound.is_finite() || bound <= 0.0 || det.abs() < bound * 1e-6 {
        return true;
    }
    // Entries whose true inverse overflows f32 also took the identity
    // fallback in the animators. Compute the inverse in f64 (adjugate,
    // mirroring the puppet animators' `safe_inverse`) instead of glam's
    // f32 `inverse()`, whose cofactor products overflow/underflow for
    // huge/tiny scales this gate legitimately passes.
    let cross = |a: (f64, f64, f64), b: (f64, f64, f64)| {
        (
            a.1 * b.2 - a.2 * b.1,
            a.2 * b.0 - a.0 * b.2,
            a.0 * b.1 - a.1 * b.0,
        )
    };
    let r0 = cross(ay, az);
    let r1 = cross(az, ax);
    let r2 = cross(ax, ay);
    let inv_det = 1.0 / det;
    let rows = [
        (r0.0 * inv_det, r0.1 * inv_det, r0.2 * inv_det),
        (r1.0 * inv_det, r1.1 * inv_det, r1.2 * inv_det),
        (r2.0 * inv_det, r2.1 * inv_det, r2.2 * inv_det),
    ];
    let t = (m.w_axis.x as f64, m.w_axis.y as f64, m.w_axis.z as f64);
    let ti = [
        -(rows[0].0 * t.0 + rows[0].1 * t.1 + rows[0].2 * t.2),
        -(rows[1].0 * t.0 + rows[1].1 * t.1 + rows[1].2 * t.2),
        -(rows[2].0 * t.0 + rows[2].1 * t.1 + rows[2].2 * t.2),
    ];
    let cols: [[f64; 4]; 4] = [
        [rows[0].0, rows[1].0, rows[2].0, 0.0],
        [rows[0].1, rows[1].1, rows[2].1, 0.0],
        [rows[0].2, rows[1].2, rows[2].2, 0.0],
        [ti[0], ti[1], ti[2], 1.0],
    ];
    // Degenerate exactly when the animators' f64 inverse would reject to
    // identity: any entry non-finite after the f32 cast.
    cols.iter().flatten().any(|&v| !(v as f32).is_finite())
}

/// Current-pose position of attachment `name`: `skinning[i]` matrices
/// (`posed_world * bind_world^-1`, as produced by the puppet animators)
/// recover each bone's posed world (`skinning * bind_world`), so an
/// object hung off a puppet attachment follows the animated bone
/// instead of staying at the bind pose. A missing/non-finite skinning
/// entry leaves that bone at its bind world. For a degenerate bind
/// (singular/non-finite — the animators' inverse fell back to
/// identity, so the skinning matrix already IS the posed world) the
/// finite skinning matrix is used as the posed world directly
/// instead of collapsing it through the degenerate bind.
pub fn attachment_point_posed(
    bones: &[PuppetBone],
    attachments: &[PuppetAttachment],
    name: &str,
    skinning: &[Mat4],
) -> Option<Vec3> {
    let bind = bind_worlds(bones);
    let posed: Vec<Mat4> = bind
        .iter()
        .enumerate()
        .map(|(i, b)| match skinning.get(i) {
            // Affine finiteness only (like the degenerate gate): a
            // projective/non-finite bottom row on the skinning or
            // bind matrix is ignored by `safe_inverse`-built
            // skinning, and recovery multiplies the affine parts so
            // the bottom row cannot poison the posed world.
            Some(s) if affine_is_finite(s) => {
                if bind_is_degenerate(b) {
                    affine_part(s)
                } else {
                    affine_part(s) * affine_part(b)
                }
            }
            _ => *b,
        })
        .collect();
    attachment_point_from_worlds(&posed, attachments, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mdat(entries: &[(u16, &str, [f32; 2])]) -> Vec<u8> {
        let mut b = b"junkMDLS0004....".to_vec();
        b.extend(b"MDAT0001\0");
        b.extend(0u32.to_le_bytes());
        b.extend((entries.len() as u16).to_le_bytes());
        for (bone, name, t) in entries {
            b.extend(bone.to_le_bytes());
            b.extend(name.as_bytes());
            b.push(0);
            let m = Mat4::from_translation(Vec3::new(t[0], t[1], 0.0));
            for v in m.to_cols_array() {
                b.extend(v.to_le_bytes());
            }
        }
        b
    }

    fn bone(parent: Option<usize>, x: f32, y: f32) -> PuppetBone {
        PuppetBone {
            name: String::new(),
            parent,
            transform: Mat4::from_translation(Vec3::new(x, y, 0.0)),
        }
    }

    #[test]
    fn out_of_range_bone_parent_does_not_panic() {
        let bones = vec![bone(Some(99), 1.0, 2.0)];
        let a = parse_attachments(&mdat(&[(0, "head", [0.0, 0.0])]));
        let p = attachment_point(&bones, &a, "head").unwrap();
        assert_eq!(p, Vec3::new(1.0, 2.0, 0.0));
    }

    #[test]
    fn parses_named_attachments() {
        let a = parse_attachments(&mdat(&[
            (2, "head", [-32.5, 116.4]),
            (0, "foot", [1.0, 2.0]),
        ]));
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].name, "head");
        assert_eq!(a[0].bone, 2);
        assert_eq!(a[1].local.w_axis.truncate(), Vec3::new(1.0, 2.0, 0.0));
    }

    #[test]
    fn missing_or_truncated_section_is_empty() {
        assert!(parse_attachments(b"MDLV0023 no attachments").is_empty());
        let mut b = mdat(&[(1, "head", [0.0, 0.0])]);
        b.truncate(b.len() - 10);
        assert!(parse_attachments(&b).is_empty());
    }

    #[test]
    fn reads_are_bounded_by_the_section_end_offset() {
        // One real entry inside the section, a bogus second entry after its end:
        // the count claims 2, but only the first may be read.
        let entry = |bone: u16, name: &str, t: [f32; 2]| {
            let mut e = bone.to_le_bytes().to_vec();
            e.extend(name.as_bytes());
            e.push(0);
            for v in Mat4::from_translation(Vec3::new(t[0], t[1], 0.0)).to_cols_array() {
                e.extend(v.to_le_bytes());
            }
            e
        };
        let first = entry(0, "head", [1.0, 2.0]);
        let second = entry(0, "tail", [9.0, 9.0]);
        let mut b = b"junkMDLS0004....".to_vec();
        let start = b.len();
        b.extend(b"MDAT0001\0");
        b.extend(0u32.to_le_bytes()); // placeholder, patched below
        b.extend(2u16.to_le_bytes()); // count claims two…
        b.extend(&first);
        let end = b.len() as u32; // absolute file offset: the section ends here
        b[start + 9..start + 13].copy_from_slice(&end.to_le_bytes());
        b.extend(&second);
        let a = parse_attachments(&b);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(a[0].name, "head");
    }

    #[test]
    fn point_does_perspective_divide_and_rejects_zero_w() {
        let bones = [bone(None, 0.0, 0.0)];
        let mut local = Mat4::IDENTITY;
        local.w_axis = glam::Vec4::new(2.0, 4.0, 6.0, 2.0);
        let a = vec![PuppetAttachment {
            name: "head".into(),
            bone: 0,
            local,
        }];
        assert_eq!(
            attachment_point(&bones, &a, "head"),
            Some(Vec3::new(1.0, 2.0, 3.0))
        );
        local.w_axis = glam::Vec4::new(2.0, 4.0, 6.0, 0.0);
        let a = vec![PuppetAttachment {
            name: "head".into(),
            bone: 0,
            local,
        }];
        assert_eq!(attachment_point(&bones, &a, "head"), None);
    }

    #[test]
    fn round21_false_mdat_candidates_do_not_shadow_real_section() {
        // False tag with a bogus section-end offset, then a false tag
        // whose first entry matrix is non-finite garbage, then the
        // real section: validation falls through to the real one.
        let mut b = b"junkMDAT0001\0".to_vec();
        b.extend(0xffff_ffffu32.to_le_bytes());
        b.extend(3u16.to_le_bytes());
        b.extend([0xffu8; 40]);
        b.extend(b"MDAT0001\0");
        b.extend(0u32.to_le_bytes()); // EOF fallback end
        b.extend(1u16.to_le_bytes());
        b.extend(0u16.to_le_bytes()); // bone 0
        b.extend(b"x\0");
        b.extend([0xffu8; 64]); // NaN matrix payload
        b.extend(&mdat(&[(0, "head", [3.0, 4.0])]));
        let a = parse_attachments(&b);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(a[0].name, "head");
        assert_eq!(a[0].local.w_axis.truncate(), Vec3::new(3.0, 4.0, 0.0));
    }

    #[test]
    fn round22_empty_false_candidate_does_not_shadow_real_section() {
        // False tag with a zero count amid following bytes, then the
        // real section: the empty candidate is invalid (its section
        // does not end at the count) and falls through.
        let mut b = b"junkMDAT0001\0".to_vec();
        b.extend(0u32.to_le_bytes());
        b.extend(0u16.to_le_bytes());
        b.extend(b"....");
        b.extend(&mdat(&[(0, "head", [3.0, 4.0])]));
        let a = parse_attachments(&b);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(a[0].name, "head");
        // A genuine empty section at EOF (count is the last field)
        // still validates as empty.
        let mut b = b"junkMDAT0001\0".to_vec();
        b.extend(0u32.to_le_bytes());
        b.extend(0u16.to_le_bytes());
        assert!(parse_attachments(&b).is_empty());
    }

    #[test]
    fn round23_empty_candidate_with_sane_end_does_not_shadow_real() {
        // False tag whose claimed end points exactly past its zero
        // count, with the real section behind it: the empty candidate
        // must not shadow the real one.
        let mut b = b"junkMDAT0001\0".to_vec();
        let start = 4usize;
        b.extend(0u32.to_le_bytes());
        b.extend(0u16.to_le_bytes());
        let end = (start + 9 + 4 + 2) as u32;
        b[start + 9..start + 13].copy_from_slice(&end.to_le_bytes());
        b.extend(&mdat(&[(0, "head", [3.0, 4.0])]));
        let a = parse_attachments(&b);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(a[0].name, "head");
    }

    #[test]
    fn round29_only_exact_mdat0001_tag_counts() {
        // An MDAT9999 lookalike with an otherwise valid payload is
        // not an attachment section; the real MDAT0001 behind it wins.
        let mut b = b"junkMDAT9999\0".to_vec();
        b.extend(0u32.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(0u16.to_le_bytes());
        b.extend(b"bad\0");
        b.extend([0u8; 64]);
        b.extend(&mdat(&[(0, "head", [3.0, 4.0])]));
        let a = parse_attachments(&b);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(a[0].name, "head");
    }

    #[test]
    fn point_follows_bone_chain() {
        let bones = [bone(None, 10.0, 0.0), bone(Some(0), 0.0, 100.0)];
        let a = parse_attachments(&mdat(&[(1, "head", [5.0, 20.0])]));
        assert_eq!(
            attachment_point(&bones, &a, "head"),
            Some(Vec3::new(15.0, 120.0, 0.0))
        );
        assert_eq!(attachment_point(&bones, &a, "tail"), None);
    }

    #[test]
    fn posed_point_follows_animated_bone() {
        // (17) Skinning matrix `posed * bind^-1` recovers the posed
        // world: translating the root bone by (10, 0) in the pose moves
        // the attachment point by the same delta; identity skinning is
        // exactly the bind pose.
        let bones = [bone(None, 10.0, 0.0), bone(Some(0), 0.0, 100.0)];
        let a = parse_attachments(&mdat(&[(1, "head", [5.0, 20.0])]));
        assert_eq!(
            attachment_point_posed(&bones, &a, "head", &[Mat4::IDENTITY, Mat4::IDENTITY]),
            Some(Vec3::new(15.0, 120.0, 0.0))
        );
        // The animator's world chain gives the child the same skinning
        // translation (posed1 = T(20,100) = skin1 * bind1).
        let skin = [
            Mat4::from_translation(Vec3::new(10.0, 0.0, 0.0)),
            Mat4::from_translation(Vec3::new(10.0, 0.0, 0.0)),
        ];
        assert_eq!(
            attachment_point_posed(&bones, &a, "head", &skin),
            Some(Vec3::new(25.0, 120.0, 0.0))
        );
        // Missing skinning entries fall back to bind worlds.
        assert_eq!(
            attachment_point_posed(&bones, &a, "head", &[]),
            Some(Vec3::new(15.0, 120.0, 0.0))
        );
    }

    #[test]
    fn round33_posed_degenerate_bind_preserves_posed_fallback() {
        // (33) A singular bind world (zero X scale here) took the
        // animators' identity inverse fallback, so the skinning
        // matrix already IS the posed world: recovering
        // `posed * bind * local` would collapse through the
        // degenerate bind (x = 110 below) instead of preserving the
        // finite posed fallback (`posed * local`, x = 105).
        let degenerate = PuppetBone {
            name: String::new(),
            parent: None,
            transform: Mat4::from_scale_rotation_translation(
                Vec3::new(0.0, 1.0, 1.0),
                glam::Quat::IDENTITY,
                Vec3::new(10.0, 0.0, 0.0),
            ),
        };
        let a = parse_attachments(&mdat(&[(0, "head", [5.0, 20.0])]));
        let skin = [Mat4::from_translation(Vec3::new(100.0, 100.0, 0.0))];
        assert_eq!(
            attachment_point_posed(&[degenerate], &a, "head", &skin),
            Some(Vec3::new(105.0, 120.0, 0.0))
        );
        // A non-finite bind takes the same fallback.
        let nan_bone = PuppetBone {
            name: String::new(),
            parent: None,
            transform: Mat4::from_scale(Vec3::splat(f32::NAN)),
        };
        assert_eq!(
            attachment_point_posed(&[nan_bone], &a, "head", &skin),
            Some(Vec3::new(105.0, 120.0, 0.0))
        );
        // A healthy bind still recovers posed = skinning * bind.
        assert_eq!(
            attachment_point_posed(&bones_for_round33(), &a, "head", &skin),
            Some(Vec3::new(115.0, 120.0, 0.0))
        );
    }

    fn bones_for_round33() -> Vec<PuppetBone> {
        vec![bone(None, 10.0, 0.0)]
    }
}
