//! Renderer-local `model.json`, `effect.json` and `material.json` types.
//!
//! These mirror `truongpaper_we_formats::{ModelJsonFile, EffectFile, EffectFboSpec,
//! EffectPassSpec, EffectBindSlot, MaterialFile, MaterialPassSpec}` field for field, with the same
//! defaults (`blending = "normal"`, `depthtest`/`depthwrite = "disabled"`, `cullmode = "nocull"`,
//! FBO `scale = 1`). They exist because the upstream types derive `serde::Deserialize` and this
//! crate has no `serde`/`serde_json` dependency, so the documents are parsed with
//! [`crate::json::Value`] instead (same pattern as `particles::ParticleFile::from_json`).
//! `constantshadervalues` entries are kept as raw [`Value`]s.
//!
//! `ModelJsonFile` additionally reads `solidlayer`, `passthrough` and `nopadding`, which the
//! upstream type does not declare but real Wallpaper Engine model files use.

use std::collections::HashMap;

use crate::json::{JsonError, Value};

#[derive(Debug, thiserror::Error)]
pub enum SceneAssetError {
    #[error("asset JSON parse error: {0}")]
    Json(#[from] JsonError),
    #[error("{0} JSON root must be an object")]
    NotAnObject(&'static str),
    #[error("{0} entry is missing required field `{1}`")]
    MissingField(&'static str, &'static str),
    #[error("{what} has {count} entries, more than the supported maximum of {max}")]
    TooManyEntries {
        what: &'static str,
        count: usize,
        max: usize,
    },
}

/// Most FBOs one `effect.json` may declare (stock effects use at most a couple).
pub const MAX_EFFECT_FBOS: usize = 32;
/// Most passes one `effect.json` may declare.
pub const MAX_EFFECT_PASSES: usize = 64;
/// Most passes one material may declare.
pub const MAX_MATERIAL_PASSES: usize = 64;
/// Most texture binds one effect pass may declare.
pub const MAX_EFFECT_BINDS: usize = 16;
/// Texture slots a material may name (`g_Texture0` .. `g_Texture7`).
pub const MAX_TEXTURE_SLOTS: usize = 8;
/// Most `combos` entries one pass may declare (stock materials use a handful; the
/// map is cloned out of the parsed document like `constantshadervalues`).
pub const MAX_COMBOS: usize = 256;
/// Most entries of one pass's `constantshadervalues` kept (stock materials use far fewer;
/// the map is deep-cloned out of the parsed document, so an uncapped one doubles a huge
/// crafted file's memory for nothing).
pub const MAX_CONSTANT_VALUES: usize = 256;
/// Most JSON nodes one constant value may hold.
const MAX_CONSTANT_VALUE_NODES: usize = 1024;
/// Largest FBO downscale divisor kept: an unbounded `scale` saturates to `u32::MAX` and
/// silently collapses the target to 1x1.
pub const MAX_FBO_SCALE: u32 = 64;

fn check_len(what: &'static str, len: usize, max: usize) -> Result<(), SceneAssetError> {
    if len > max {
        Err(SceneAssetError::TooManyEntries {
            what,
            count: len,
            max,
        })
    } else {
        Ok(())
    }
}

/// The authored value behind `{ "value": … }` wrapper(s): an object
/// whose every key is `value` unwraps (repeatedly, last duplicate
/// wins), anything else is itself. Scalar getters below unwrap through
/// this so wrapped forms (`"scale": {"value": 2}`, a material
/// `"shader": {"value": "x"}`) read like their bare spellings.
pub(crate) fn unwrap_value(mut v: &Value) -> &Value {
    loop {
        match v {
            // Sole-value wrappers (`{"value": …}`, repeated keys all
            // `value`) and binding-shaped wrappers (`{"user": …, "value":
            // …}`, `{"script": …, "value": …}`): both strip to the last
            // `value`, recursively (a binding whose value is itself a
            // binding/wrapper unwraps all the way down). An object with
            // any other key (a real spec: `{"op": …, "value": …}`, an FBO
            // entry, …) is itself, never stripped.
            Value::Object(entries)
                if !entries.is_empty()
                    && entries.iter().any(|(k, _)| k == "value")
                    && entries.iter().all(|(k, _)| {
                        matches!(k.as_str(), "value" | "user" | "script" | "scriptproperties")
                    }) =>
            {
                match entries.iter().rev().find(|(k, _)| k == "value") {
                    Some((_, inner)) => v = inner,
                    None => return v,
                }
            }
            _ => return v,
        }
    }
}

fn get_unwrapped<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get(key).map(unwrap_value)
}

/// Failure-path multi-key unwrap, mirroring the schema parser's
/// `failure_value_member_unwrap` (round-47): a multi-key
/// `{"value": …, "extra": …}` object is legitimate data in general and
/// `unwrap_value` leaves it alone — but in a position that requires a
/// specific non-object shape (a scalar field, a whole list field, a
/// texture/combo scalar), a raw object there cannot convert at all,
/// so its `value` member is the authored payload: unwrap it
/// (repeating through `unwrap_value` layers and further multi-key
/// `value` members) instead of yielding empty/placeholder. Objects
/// without a `value` member pass through unchanged, so callers only
/// reach for this after their primary parse has failed.
pub(crate) fn failure_value_member_unwrap(mut v: &Value) -> &Value {
    loop {
        match v {
            Value::Object(entries) => match entries.iter().rev().find(|(k, _)| k == "value") {
                Some((_, inner)) => v = unwrap_value(inner),
                None => break,
            },
            _ => break,
        }
    }
    v
}

/// Placeholder-gated failure unwrap (mirroring the schema's
/// `failure_unwrap_tolerant_entry`): a multi-key wrapper object is
/// unwrapped to its `value` member ONLY when it carries none of the
/// target spec's real data keys — an object with real spec keys parses
/// as data for that spec (however default-valued its siblings), not as
/// the placeholder a bare wrapper around the authored entry would
/// yield, so it is kept verbatim. Repeats through further wrapper
/// layers, stopping at the first layer that carries a data key.
pub(crate) fn failure_unwrap_gated<'a>(mut v: &'a Value, data_keys: &[&str]) -> &'a Value {
    loop {
        match v {
            Value::Object(entries) => {
                if entries.iter().any(|(k, _)| data_keys.contains(&k.as_str())) {
                    break;
                }
                match entries.iter().rev().find(|(k, _)| k == "value") {
                    Some((_, inner)) => v = unwrap_value(inner),
                    None => break,
                }
            }
            _ => break,
        }
    }
    v
}

/// Real spec keys of the asset entry shapes [`entry_unwrapped`] feeds
/// (effect FBO/pass/bind and material pass): a multi-key entry carrying
/// any of these is data for its parser, not a wrapper around one.
const ASSET_ENTRY_DATA_KEYS: &[&str] = &[
    "name",
    "index",
    "scale",
    "format",
    "width",
    "height",
    "fit",
    "unique",
    "clear",
    "uvs",
    "conditions",
    "condition",
    "material",
    "command",
    "target",
    "source",
    "bind",
    "shader",
    "blending",
    "depthtest",
    "depthwrite",
    "cullmode",
    "textures",
    "combos",
    "constantshadervalues",
];

/// Real spec keys of the asset root shapes [`unwrap_asset_root`] feeds
/// (model/effect/material documents).
const ASSET_ROOT_DATA_KEYS: &[&str] = &[
    "material",
    "puppet",
    "width",
    "height",
    "autosize",
    "fullscreen",
    "solidlayer",
    "passthrough",
    "nopadding",
    "name",
    "fbos",
    "passes",
];

/// [`unwrap_value`] with the failure-path multi-key unwrap applied
/// when the result is still an object: the scalar-position variant
/// (mirroring `authored_convertible`'s conversion-failure branch).
/// Sole-element arrays step too (`["x"]`, `{"value": ["x"]}` after a
/// failure landing, `[[1]]`): a one-element array in a scalar
/// position is the authored scalar, and the fixed-point loop keeps
/// sole/failure crossings (`[{"value": …}]`, `{"value": […],
/// "extra": …}`) unwrapping to the same scalar every spelling
/// reaches.
pub(crate) fn scalar_unwrapped(v: &Value) -> &Value {
    let mut u = v;
    loop {
        let u1 = unwrap_value(u);
        let next = match u1 {
            Value::Array(items) if items.len() == 1 => &items[0],
            Value::Object(_) => failure_value_member_unwrap(u1),
            other => other,
        };
        if std::ptr::eq(next, u) {
            return next;
        }
        u = next;
    }
}

fn get_scalar_unwrapped<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get(key).map(scalar_unwrapped)
}

fn get_str(v: &Value, key: &str) -> Option<String> {
    get_scalar_unwrapped(v, key)
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn get_string_or(v: &Value, key: &str, default: &str) -> String {
    get_str(v, key).unwrap_or_else(|| default.to_string())
}

/// Bool coercion mirroring `coerce_bool` in the scene schema: booleans
/// as-is, `"true"`/`"1"`/`"false"`/`"0"` and float-form numeric strings
/// (`"1.0"`), numbers by zero/non-zero — over the unwrapped value, so
/// model bools authored as `1`, `"true"` or `{"value": true}` count.
fn get_bool(v: &Value, key: &str) -> Option<bool> {
    match get_scalar_unwrapped(v, key)? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => {
            let t = s.trim().to_ascii_lowercase();
            match t.as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => t
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .map(|n| n != 0.0),
            }
        }
        Value::Number(n) | Value::BigNumber(n, _) if n.is_finite() => Some(*n != 0.0),
        _ => None,
    }
}

/// Loose bool: JSON bool, `"true"`/`"false"` string, or a number (`0` is
/// false, anything else true) — FBO flags appear in all three spellings.
fn get_bool_loose(v: &Value, key: &str) -> Option<bool> {
    match get_scalar_unwrapped(v, key)? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => {
                let t = s.trim();
                t.parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .map(|n| n != 0.0)
            }
        },
        Value::Number(n) | Value::BigNumber(n, _) if n.is_finite() => Some(*n != 0.0),
        _ => None,
    }
}

/// `[u0, v0, u1, v1]` UV sub-rectangle, when declared as four numbers.
fn get_uvs(v: &Value) -> Option<[f32; 4]> {
    // Whole-field failure-unwrap: a multi-key `{"value":[…],"extra":…}`
    // uvs wrapper unwraps to its list when the authored form is not an
    // array (mirroring the schema list fields).
    let raw = get_unwrapped(v, "uvs")?;
    let list = if matches!(raw, Value::Array(_)) {
        raw
    } else {
        failure_value_member_unwrap(raw)
    };
    // Sole-array whole-field (`"uvs": [[0,0,1,1]]`): flatten like the
    // list fields, or the wrapped rect reads as a one-element list.
    let items = flatten_sole_array_items(list.as_array()?.iter().collect());
    if items.len() != 4 {
        return None;
    }
    let mut out = [0.0f32; 4];
    for (i, item) in items.iter().enumerate() {
        // Numeric-only parse: `condition_number` maps bools to 1.0/0.0,
        // which silently turned a bool UV component into a full/empty
        // sub-rect instead of falling back to the full target.
        out[i] = match scalar_unwrapped(item) {
            Value::Number(n) | Value::BigNumber(n, _) if n.is_finite() => *n as f32,
            Value::String(s) => s.trim().parse::<f32>().ok().filter(|n| n.is_finite())?,
            _ => return None,
        };
        if !out[i].is_finite() {
            return None;
        }
    }
    Some(out)
}

/// Accepts JSON numbers and numeric strings (`"1920"`), like loosely typed WE files.
/// Non-finite values (`"inf"`, `1e999` already rejected by the JSON parser) are treated as
/// absent instead of saturating into absurd widths/scales downstream.
fn get_number(v: &Value, key: &str) -> Option<f64> {
    match get_scalar_unwrapped(v, key)? {
        Value::Number(n) | Value::BigNumber(n, _) => n.is_finite().then_some(*n),
        Value::String(s) => s.trim().parse().ok().filter(|n: &f64| n.is_finite()),
        _ => None,
    }
}

/// One list entry unwrapped for its spec parser: sole-`value`
/// wrappers via [`unwrap_value`], then a multi-key
/// `{"value": {…spec…}, "extra": …}` entry through the failure-path
/// unwrap (the entry position requires a spec object, and none of
/// the FBO/bind/pass spec shapes carry a top-level `value` member,
/// so the wrapper's `value` member is the authored spec).
fn entry_unwrapped(v: &Value) -> &Value {
    let u = unwrap_value(v);
    if matches!(u, Value::Object(_)) {
        // Placeholder-gated: an entry carrying real spec keys (a
        // declared FBO `name`, a bind `index`, a pass `shader`, …) is
        // data for its parser and kept, even with a `value` member.
        failure_unwrap_gated(u, ASSET_ENTRY_DATA_KEYS)
    } else {
        u
    }
}

/// Sole-array flattening for list fields, at both levels (mirroring
/// the schema parser's `tolerant_list`): a field-level sole nested
/// array (`"passes": [[…]]`) flattens to its inner list repeatedly,
/// and each entry that is itself a sole-element array (`[[…], …]`)
/// unwraps to the entry object inside it. Without the field level
/// the inner array became one bogus entry (and errored the whole
/// file); without the entry level a wrapped entry did the same.
fn flatten_sole_array_items<'a>(mut items: Vec<&'a Value>) -> Vec<&'a Value> {
    // Field level: `[[…]]` -> inner list, repeatedly through any
    // `{value}` wrappers around the sole element. A sole multi-key
    // wrapper holding the array (`[{"value":[…],"extra":…}]`) flattens
    // too (failure-unwrap, only taken when the candidate actually is
    // an array, mirroring the schema `tolerant_list`).
    while items.len() == 1 {
        let only = unwrap_value(items[0]);
        match only {
            Value::Array(inner) => items = inner.iter().collect(),
            // Placeholder/data-key gated like the entry level below
            // (and `entry_unwrapped`): a sole genuine spec object
            // carrying real spec keys plus a `value` member is the
            // one authored entry, not a wrapper around a list.
            _ => match failure_unwrap_gated(only, ASSET_ENTRY_DATA_KEYS) {
                Value::Array(inner) => items = inner.iter().collect(),
                _ => break,
            },
        }
    }
    // Entry level: a sole-element array entry unwraps (through any
    // `{value}` layers) to the entry inside it, repeatedly; an entry
    // held as a multi-key `{"value": {…spec…}, "extra": …}` wrapper
    // failure-unwraps to the spec inside it (FBO/bind/pass entries).
    items
        .into_iter()
        .map(|entry| {
            let mut cur = entry;
            loop {
                let u = unwrap_value(cur);
                match u {
                    Value::Array(inner) if inner.len() == 1 => cur = &inner[0],
                    Value::Object(_) => {
                        // Placeholder-gated like `entry_unwrapped`: a
                        // sole-array entry carrying real spec keys is
                        // the authored entry, not a wrapper around one.
                        let failed = failure_unwrap_gated(u, ASSET_ENTRY_DATA_KEYS);
                        if std::ptr::eq(failed, u) {
                            break cur;
                        }
                        cur = failed;
                    }
                    _ => break cur,
                }
            }
        })
        .collect()
}

fn get_array<'a>(v: &'a Value, key: &str) -> Vec<&'a Value> {
    match get_unwrapped(v, key) {
        Some(Value::Array(items)) => flatten_sole_array_items(items.iter().collect()),
        // Whole-field failure-unwrap (mirroring the schema
        // `unwrap_list_field`): a multi-key `{"value":[…],"extra":…}`
        // wrapper is not an array to `unwrap_value`, so its `value`
        // member is the authored list.
        // Sole-element form: a single spec object where the list belongs
        // (`"passes": {…}` / `"fbos": {…}` / `"bind": {…}` instead of a
        // one-element array) reads as that one element, not as empty
        // (through the same failure-unwrap when the sole object is a
        // multi-key wrapper around the spec).
        Some(obj @ Value::Object(entries)) if !entries.is_empty() => {
            // Placeholder-gated single-entry form: a sole spec object
            // carrying real spec keys stands as the one element;
            // only a bare wrapper unwraps to its `value` spec.
            let gated = failure_unwrap_gated(obj, ASSET_ENTRY_DATA_KEYS);
            match gated {
                Value::Array(items) => flatten_sole_array_items(items.iter().collect()),
                Value::Object(_) => flatten_sole_array_items(vec![gated]),
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// Whole-field sole-array unwrap for map/list fields whose parser
/// keys off the field's object/array shape directly (`uvs`,
/// `combos`, `constantshadervalues`): a sole-element array wrapping
/// the payload (`"combos": [{…}]`, repeatedly, through `{value}`
/// layers) reads as the payload inside it, mirroring
/// [`flatten_sole_array_items`]' field level. A sole scalar element
/// is left alone (the field keeps its non-map shape and fails soft
/// in the caller, as before).
fn sole_array_whole_field<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    let mut cur = get_unwrapped(v, key)?;
    loop {
        match cur {
            Value::Array(items) if items.len() == 1 => {
                let inner = unwrap_value(&items[0]);
                if matches!(inner, Value::Array(_) | Value::Object(_)) {
                    cur = inner;
                    continue;
                }
                return Some(cur);
            }
            _ => return Some(cur),
        }
    }
}

/// Asset-root unwrap for the `Model`/`Effect`/`Material` `from_json`
/// entry points: a document held behind sole-`value` wrappers
/// (`{"value": {…}}`), a multi-key wrapper whose `value` member is
/// the root object/array, or a sole-element array (`[{…}]`,
/// repeatedly) reads as the object inside it, like the field-level
/// unwraps. A genuine multi-entry array (or any scalar) is left
/// alone so the `expect_object` error below still reports it.
fn unwrap_asset_root<'a>(mut v: &'a Value) -> &'a Value {
    loop {
        v = unwrap_value(v);
        if let Value::Array(items) = v {
            if items.len() == 1 {
                let inner = unwrap_value(&items[0]);
                if inner.is_object() || matches!(inner, Value::Array(_)) {
                    v = inner;
                    continue;
                }
            }
            return v;
        }
        // Multi-key root wrapper (`{"value": {…root…}, "extra": …}`,
        // possibly behind the sole-array-of-one above): the root
        // position requires an object/array payload, so failure-unwrap
        // when the `value` member actually is one. A scalar `value`
        // member leaves the object itself for `expect_object` and the
        // missing-field errors downstream, as before.
        // Placeholder-gated: a root object carrying real document keys
        // (`passes`, `material`, `fbos`, …) is the authored document,
        // not a wrapper — its `value` member does not win.
        if matches!(v, Value::Object(_)) {
            let failed = failure_unwrap_gated(v, ASSET_ROOT_DATA_KEYS);
            if !std::ptr::eq(failed, v) && (failed.is_object() || matches!(failed, Value::Array(_)))
            {
                v = failed;
                continue;
            }
        }
        return v;
    }
}

fn expect_object(v: &Value, what: &'static str) -> Result<(), SceneAssetError> {
    if v.is_object() {
        Ok(())
    } else {
        Err(SceneAssetError::NotAnObject(what))
    }
}

/// `textures: ["bg", null, ...]` -> `[Some("bg"), None, ...]`. Slots past the eighth are
/// dropped: WE shaders only have `g_Texture0`..`g_Texture7`, so nothing can bind them.
fn parse_texture_slots(v: &Value) -> Vec<Option<String>> {
    get_array(v, "textures")
        .iter()
        .take(MAX_TEXTURE_SLOTS)
        .map(|t| {
            // Whitespace-only slots are no texture at all (trim-empty ->
            // `None`, position preserved); a padded real name is trimmed.
            // Entry failure-unwrap: a multi-key string entry
            // (`{"value":"bg.png","extra":1}`) unwraps its `value`
            // before `as_str`, like the schema texture slots.
            scalar_unwrapped(t).as_str().and_then(|s| {
                let s = s.trim();
                (!s.is_empty()).then(|| s.to_string())
            })
        })
        .collect()
}

/// `combos: { "NAME": 1 }`. Booleans map to 0/1; non-numeric values are skipped.
fn parse_combos(v: &Value) -> HashMap<String, i32> {
    // A sole-`"value"` combos map (`{"value": 3}` — a combo literally named
    // `value`) must not collapse through the whole-map unwrap to the scalar
    // `3`: try the raw object as the combos map first, and only fall back
    // to the unwrapped object when the raw entries parse to nothing (the
    // binding/wrapper spelling `{"value": {"NAME": 1}}`).
    let parse_entries = |entries: &Vec<(String, Value)>| -> HashMap<String, i32> {
        let mut out = HashMap::new();
        // Insertion order (first appearance of each kept key), for the
        // cap-after-dedup below.
        let mut order: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Dedup/evict over the FULL entry list first (bounded by the
        // already-parsed input): capping at MAX_COMBOS before dedup
        // dropped unique later keys whenever the first cap-many raw
        // entries contained duplicates. The cap applies after dedup.
        for (k, val) in entries.iter() {
            // Fractional combo values are rejected, not truncated (`1.9`
            // must not silently become combo 1); out-of-i32-range saturates
            // in an `as` cast, so those are rejected too.
            // Entry failure-unwrap: a multi-key combo value
            // (`{"value":true,"extra":1}`) unwraps its `value` before
            // the scalar match, mirroring the schema combos map.
            let n = match scalar_unwrapped(val) {
                Value::Number(n) | Value::BigNumber(n, _)
                    if n.is_finite()
                        && n.fract() == 0.0
                        && *n >= i32::MIN as f64
                        && *n <= i32::MAX as f64 =>
                {
                    Some(*n as i32)
                }
                Value::Bool(b) => Some(i32::from(*b)),
                // Integral float strings (`"1.0"`) count like numeric 1.0:
                // WE writes combo values through float formatting sometimes.
                Value::String(s) => {
                    s.trim()
                        .parse::<i32>()
                        .ok()
                        .or_else(|| match s.trim().parse::<f64>() {
                            Ok(v)
                                if v.is_finite()
                                    && v.fract() == 0.0
                                    && v >= i32::MIN as f64
                                    && v <= i32::MAX as f64 =>
                            {
                                Some(v as i32)
                            }
                            _ => None,
                        })
                }
                _ => None,
            };
            // Last-wins eviction regardless of parse success: a later
            // duplicate key (even unparseable) evicts the earlier entry.
            // Keys are trimmed at parse (`" MASK "` is the same combo as
            // `"MASK"`; an empty-after-trim key names no combo).
            let key = k.trim().to_string();
            out.remove(&key);
            if let Some(n) = n {
                if !key.is_empty() {
                    if seen.insert(key.clone()) {
                        order.push(key.clone());
                    }
                    out.insert(key, n);
                }
            }
        }
        // Cap after dedup: keep the first MAX_COMBOS unique keys (in
        // first-appearance order) when the deduped map still exceeds
        // the cap — an uncapped clone of a huge crafted combos object
        // would double its memory for nothing.
        if out.len() > MAX_COMBOS {
            let keep: std::collections::HashSet<&str> = order
                .iter()
                .filter(|k| out.contains_key(*k))
                .take(MAX_COMBOS)
                .map(String::as_str)
                .collect();
            out.retain(|k, _| keep.contains(k.as_str()));
        }
        out
    };
    let raw = v.get("combos");
    let unwrapped = get_unwrapped(v, "combos");
    // Unwrapped preference when every raw key is binding-shaped
    // (mirrors `parse_constants`): `{"user": 1, "value": {"MASK": 1}}`
    // parses raw to a spurious numeric `user` combo, which the
    // raw-first fallback below would return without ever trying the
    // unwrapped map. A legit combo literally named `value` keeps the
    // raw spelling because its unwrapped form is a scalar, not a map.
    let raw_entries = match raw {
        Some(Value::Object(entries)) => Some(entries),
        _ => None,
    };
    let is_binding_key =
        |k: &String| matches!(k.trim(), "value" | "user" | "script" | "scriptproperties");
    let use_unwrapped = raw_entries.is_some_and(|entries| {
        !entries.is_empty()
            && entries.iter().all(|(k, _)| is_binding_key(k))
            && matches!(unwrapped, Some(Value::Object(_)))
    });
    let mut candidates: Vec<&Vec<(String, Value)>> = Vec::new();
    if use_unwrapped {
        if let Some(Value::Object(entries)) = unwrapped {
            candidates.push(entries);
        }
    } else {
        if let Some(Value::Object(entries)) = raw {
            candidates.push(entries);
        }
        if let Some(Value::Object(entries)) = unwrapped {
            if !candidates.iter().any(|c| std::ptr::eq(*c, entries)) {
                candidates.push(entries);
            }
        }
    }
    // Whole-map failure candidates BEFORE the raw candidates: a
    // multi-key wrapper (`{"value":{"MASK":1},"extra":9}`) parses its
    // filler entries (`extra: 9`) to a spurious non-empty map, so as
    // a fallback behind raw it never won — the failure-unwrapped
    // inner map is the authored combos map (mirroring the schema
    // `combos_map`) and is tried first (empty-gated by the loop
    // below, so a legit map whose failure landing parses to nothing
    // still falls back to raw). The sole×failure cross candidates
    // get the same priority for the same reason.
    let mut failure_entries: Option<&Vec<(String, Value)>> = None;
    if let Some(Value::Object(entries)) =
        get_unwrapped(v, "combos").map(failure_value_member_unwrap)
    {
        failure_entries = Some(entries);
        if !candidates.iter().any(|c| std::ptr::eq(*c, entries)) {
            candidates.push(entries);
        }
    }
    // Sole-array whole-field (`"combos": [{"MASK": 1}]`): the wrapped
    // map is the combos map, behind the object-only candidates above.
    // Sole-array × failure crossings iterate TOGETHER with the plain
    // candidates (empty-gated by the loop below): a sole-array element
    // that is itself a multi-key failure wrapper
    // (`[{"value": {"MASK": 1}, "extra": …}]`), or a failure wrapper
    // whose `value` is a sole-element array (`{"value": [{…}],
    // "extra": …}`), reached neither candidate above — the sole-array
    // candidate parsed the wrapper entries (spurious/empty) and the
    // failure candidate was a non-object array. Cross candidates are
    // pushed BEFORE the plain sole-array candidate so a wrapper's
    // filler entries cannot win over the real inner map.
    fn sole_step(mut cur: &Value) -> &Value {
        loop {
            match cur {
                Value::Array(items) if items.len() == 1 => {
                    let inner = unwrap_value(&items[0]);
                    if matches!(inner, Value::Array(_) | Value::Object(_)) {
                        cur = inner;
                        continue;
                    }
                    return cur;
                }
                _ => return cur,
            }
        }
    }
    let mut cross_bases: Vec<&Value> = Vec::new();
    if let Some(sole) = sole_array_whole_field(v, "combos") {
        cross_bases.push(sole);
    }
    if let Some(u) = get_unwrapped(v, "combos") {
        cross_bases.push(failure_value_member_unwrap(u));
    }
    let mut cross_candidates: Vec<&Vec<(String, Value)>> = Vec::new();
    for base in cross_bases {
        // Walk the sole×failure chain for this base, then offer the
        // DEEPEST candidates first: the plain base entries (the
        // wrapper itself) parse their filler keys (`extra: 9`) to a
        // spurious non-empty map that would shadow the real inner
        // map deeper in the chain.
        let mut chain: Vec<&Value> = Vec::new();
        let mut cur = sole_step(base);
        loop {
            match cur {
                Value::Object(entries) => {
                    chain.push(cur);
                    let _ = entries;
                    let failed = failure_value_member_unwrap(cur);
                    if std::ptr::eq(failed, cur) {
                        break;
                    }
                    cur = sole_step(failed);
                }
                _ => break,
            }
        }
        // Deepest failure/sole landing first, the plain base last.
        for cand in chain
            .iter()
            .rev()
            .take(chain.len().saturating_sub(1))
            .chain(chain.iter().take(1))
        {
            if let Value::Object(entries) = cand {
                if !candidates.iter().any(|c| std::ptr::eq(*c, entries))
                    && !cross_candidates.iter().any(|c| std::ptr::eq(*c, entries))
                {
                    cross_candidates.push(entries);
                }
            }
        }
        // The plain base object (sole candidate below re-adds it when
        // it is the sole-array result; add it here for the
        // failure-array base whose sole landing is not re-added).
        if let Some(first) = chain.first() {
            if let Value::Object(entries) = first {
                if !candidates.iter().any(|c| std::ptr::eq(*c, entries))
                    && !cross_candidates.iter().any(|c| std::ptr::eq(*c, entries))
                {
                    cross_candidates.push(entries);
                }
            }
        }
    }
    let cross_priority = cross_candidates.clone();
    candidates.extend(cross_candidates);
    if let Some(Value::Object(entries)) = sole_array_whole_field(v, "combos") {
        if !candidates.iter().any(|c| std::ptr::eq(*c, entries)) {
            candidates.push(entries);
        }
    }
    // Failure/cross candidates first (see above), then the plain
    // raw/unwrapped/sole candidates in their original order.
    let candidates: Vec<&Vec<(String, Value)>> = {
        let mut ordered: Vec<&Vec<(String, Value)>> = Vec::new();
        for entries in failure_entries
            .into_iter()
            .chain(cross_priority.iter().copied())
            .chain(candidates.iter().copied())
        {
            if !ordered.iter().any(|c| std::ptr::eq(*c, entries)) {
                ordered.push(entries);
            }
        }
        ordered
    };
    let mut out = HashMap::new();
    for entries in candidates {
        out = parse_entries(entries);
        if !out.is_empty() {
            break;
        }
    }
    out
}

fn value_node_count(v: &Value, budget: &mut usize) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    match v {
        Value::Array(items) => items.iter().all(|i| value_node_count(i, budget)),
        Value::Object(entries) => entries.iter().all(|(_, val)| value_node_count(val, budget)),
        _ => true,
    }
}

fn parse_constants(v: &Value) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    // Binding-shaped whole map (`{"user": …, "value": {…}}` /
    // sole-`value`): like `parse_combos`, try the raw object first and
    // fall back to the unwrapped object when the raw keys are
    // binding/meta only (`value`/`user`/`script`/`scriptproperties`) —
    // a raw-only read lost every constant behind such a wrapper. A
    // legit constant literally named `value` keeps the raw spelling
    // when the unwrapped form is not an object map.
    let is_binding_key =
        |k: &String| matches!(k.trim(), "value" | "user" | "script" | "scriptproperties");
    let raw_entries = match v.get("constantshadervalues") {
        Some(Value::Object(entries)) => Some(entries),
        _ => None,
    };
    // Sole-value gate: a map holding ONLY `value` (no binding key)
    // is a legit constant literally named `value` — its object
    // payload is the constant's value, not a wrapper around the
    // map (the schema side keeps `{"value": 2.5}` as that constant).
    // The unwrapped preference needs an actual binding key
    // (`user`/`script`/`scriptproperties`) beside the value.
    let use_unwrapped = raw_entries.is_some_and(|entries| {
        !entries.is_empty()
            && entries.iter().all(|(k, _)| is_binding_key(k))
            && entries.iter().any(|(k, _)| k.trim() != "value")
            && matches!(
                get_unwrapped(v, "constantshadervalues"),
                Some(Value::Object(_))
            )
    });
    let plain_entries = if use_unwrapped {
        match get_unwrapped(v, "constantshadervalues") {
            Some(Value::Object(entries)) => Some(entries),
            _ => raw_entries,
        }
    } else {
        raw_entries
    };
    // Sole-array × failure cross (like `parse_combos`): walk the raw
    // field through sole-element arrays and multi-key `value`-member
    // failure unwraps TOGETHER to the deepest object landing —
    // `[{"value": {…map…}, "extra": …}]` and
    // `{"value": [{…map…}], "extra": …}` reached neither the plain
    // object read nor the sole-array candidate (which parsed the
    // wrapper's filler keys instead). The cross candidate is tried
    // FIRST (empty-gated by the loop below): the wrapper entries parse
    // non-empty bogus constants (`value`/`extra`) that would shadow
    // the real inner map. A landing that is not an object (a legit
    // scalar constant named `value`) yields no cross candidate.
    let cross_entries: Option<&Vec<(String, Value)>> = (|| {
        let mut cur = v.get("constantshadervalues")?;
        let mut stepped = false;
        let mut via_array = false;
        let mut failure_stepped = false;
        loop {
            cur = unwrap_value(cur);
            match cur {
                Value::Array(items) if items.len() == 1 => {
                    let inner = unwrap_value(&items[0]);
                    if matches!(inner, Value::Object(_) | Value::Array(_)) {
                        cur = inner;
                        stepped = true;
                        via_array = true;
                        continue;
                    }
                    break;
                }
                Value::Object(entries) => {
                    // Sole-value map gate (see `use_unwrapped`): a
                    // plain authored map reached directly may hold a
                    // legit `value` constant — failure-unwrapping it
                    // hijacks that constant and drops its siblings.
                    // The failure step fires only for binding-shaped
                    // wrappers, a sole-array crossing (the element
                    // cannot itself be the authored map, and only
                    // once: the landing map is the candidate as-is),
                    // or a sole-element-array `value` payload.
                    let sole_array_payload = matches!(
                        entries.iter().rev().find(|(k, _)| k == "value").map(|(_, v)| v),
                        Some(Value::Array(items)) if items.len() == 1
                            && matches!(unwrap_value(&items[0]), Value::Object(_) | Value::Array(_))
                    );
                    let binding_gated = entries
                        .iter()
                        .any(|(k, _)| matches!(k.trim(), "user" | "script" | "scriptproperties"));
                    if (!via_array && !binding_gated && !sole_array_payload)
                        || (via_array && failure_stepped)
                    {
                        break;
                    }
                    let failed = failure_value_member_unwrap(cur);
                    if std::ptr::eq(failed, cur) {
                        break;
                    }
                    cur = failed;
                    stepped = true;
                    failure_stepped = true;
                }
                _ => break,
            }
        }
        if stepped {
            if let Value::Object(entries) = cur {
                return Some(entries);
            }
        }
        None
    })();
    // Candidate order: cross landing, then the plain selected map,
    // then the sole-array whole-field map (`"constantshadervalues":
    // [{…}]` when no object candidate read).
    let mut candidates: Vec<&Vec<(String, Value)>> = Vec::new();
    if let Some(entries) = cross_entries {
        candidates.push(entries);
    }
    if let Some(entries) = plain_entries {
        if !candidates.iter().any(|c| std::ptr::eq(*c, entries)) {
            candidates.push(entries);
        }
    }
    if let Some(Value::Object(entries)) = sole_array_whole_field(v, "constantshadervalues") {
        if !candidates.iter().any(|c| std::ptr::eq(*c, entries)) {
            candidates.push(entries);
        }
    }
    let parse_list = |entries: &Vec<(String, Value)>| -> HashMap<String, Value> {
        let mut out = HashMap::new();
        // Dedup/evict over the full entry list, cap after dedup (see
        // `parse_entries`): a raw `take(MAX)` first dropped unique
        // later keys behind early duplicates.
        let mut order: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (k, val) in entries.iter() {
            let mut budget = MAX_CONSTANT_VALUE_NODES;
            // Last-wins eviction regardless of budget: a later duplicate
            // that is over-budget evicts the earlier entry. Keys are
            // trimmed at parse (`" g_Speed "` is `g_Speed`; an
            // empty-after-trim key names no uniform).
            let key = k.trim().to_string();
            out.remove(&key);
            if value_node_count(val, &mut budget) && !key.is_empty() {
                if seen.insert(key.clone()) {
                    order.push(key.clone());
                }
                out.insert(key, val.clone());
            }
        }
        if out.len() > MAX_CONSTANT_VALUES {
            let keep: std::collections::HashSet<&str> = order
                .iter()
                .filter(|k| out.contains_key(*k))
                .take(MAX_CONSTANT_VALUES)
                .map(String::as_str)
                .collect();
            out.retain(|k, _| keep.contains(k.as_str()));
        }
        out
    };
    for entries in candidates {
        out = parse_list(entries);
        if !out.is_empty() {
            break;
        }
    }
    out
}

/// `models/*.json`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelJsonFile {
    pub material: String,
    pub puppet: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub autosize: Option<bool>,
    pub fullscreen: Option<bool>,
    pub solidlayer: Option<bool>,
    pub passthrough: Option<bool>,
    pub nopadding: Option<bool>,
}

impl ModelJsonFile {
    pub fn from_json_str(src: &str) -> Result<Self, SceneAssetError> {
        Self::from_json(&Value::parse(src)?)
    }

    pub fn from_json(v: &Value) -> Result<Self, SceneAssetError> {
        let v = unwrap_asset_root(v);
        expect_object(v, "model")?;
        Ok(Self {
            // Paths are trimmed (and empty-filtered) at parse: an
            // untrimmed `" materials/x "` missed the VFS lookup, and a
            // whitespace-only puppet read as a real puppet path.
            material: get_string_or(v, "material", "").trim().to_string(),
            puppet: get_str(v, "puppet")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            // Fractional declared sizes are invalid (like the
            // scale/fit fields): truncating `100.9` to 100 silently
            // overrode the texture-size fallback with a wrong size.
            // Zero dims are absent dims: a 0 width/height sized the
            // model to nothing instead of taking the texture-size
            // fallback.
            width: get_number(v, "width")
                .filter(|n| *n > 0.0 && *n <= i32::MAX as f64 && n.fract() == 0.0)
                .map(|n| n as i32),
            height: get_number(v, "height")
                .filter(|n| *n > 0.0 && *n <= i32::MAX as f64 && n.fract() == 0.0)
                .map(|n| n as i32),
            autosize: get_bool(v, "autosize"),
            fullscreen: get_bool(v, "fullscreen"),
            solidlayer: get_bool(v, "solidlayer"),
            passthrough: get_bool(v, "passthrough"),
            nopadding: get_bool(v, "nopadding"),
        })
    }
}

/// One `conditions` entry of an effect pass/bind/FBO: a combo (or user
/// property) compared against a value. The equal form is
/// `"conditions": [{ "PASSES": 4 }]`; WE 2.x also writes comparison objects
/// (`{ "PASSES": { "op": "ge", "value": 4 } }`), gizmo-style in-lists
/// (`{ "SHAPE": [1, 2] }`), and the singular `"condition"` key. `op` is one
/// of `eq` (default), `ge`, `gt`, `le`, `lt`, `ne`, `in`.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectCondition {
    pub name: String,
    pub op: String,
    pub value: f64,
    /// Candidate values for `op == "in"`.
    pub values: Vec<f64>,
}

impl EffectCondition {
    /// Whether `actual` satisfies this condition.
    pub fn matches(&self, actual: f64) -> bool {
        if !actual.is_finite() {
            return false;
        }
        match self.op.as_str() {
            "ge" => actual >= self.value,
            "gt" => actual > self.value,
            "le" => actual <= self.value,
            "lt" => actual < self.value,
            "ne" => (actual - self.value).abs() > 1e-9,
            // Unsatisfiable marker (empty/all-nonnumeric in-lists):
            // no actual value can satisfy it.
            "never" => false,
            // A scalar `op: "in"` carries its single candidate in `value`
            // (`values` empty): match equality against it, not the empty list.
            "in" => {
                if self.values.is_empty() {
                    (actual - self.value).abs() < 1e-9
                } else {
                    self.values.iter().any(|v| (actual - *v).abs() < 1e-9)
                }
            }
            _ => (actual - self.value).abs() < 1e-9,
        }
    }
}

fn condition_number(v: &Value) -> Option<f64> {
    // Condition-object VALUE EXTRACTION (the `usable` check and the
    // scalar extraction in `condition_from_value`): sole-`value`
    // unwrapping only. The round-49 multi-key failure-unwrap here
    // regressed named condition objects: `{"op": "ge", "value":
    // {"op": "lt", "value": 3}}` read the INNER object's `value` (3)
    // as the outer condition's value (and an in-list of one named
    // object matched that number) instead of the value being
    // unusable — the outer condition must fall back to its
    // `condition` spelling / demote to the never marker, never
    // extract a nested condition object's member. Multi-key failure
    // unwrapping is reserved for scalar LEAF positions after shape
    // validation (`condition_number_leaf`, in-list members).
    match unwrap_value(v) {
        Value::Number(n) | Value::BigNumber(n, _) if n.is_finite() => Some(*n),
        Value::Bool(b) => Some(f64::from(*b)),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
        // Pure-scalar multi-key wrapper (`{"value": 4, "extra": …}`):
        // no `op`/`name` anywhere along the failure-unwrap chain, so
        // the guarded leaf path may read its scalar. A named/pure
        // condition object stays unusable here (see above).
        Value::Object(_) => condition_number_leaf(v),
        _ => None,
    }
}

/// [`condition_number`] for scalar LEAF positions whose shape was
/// already validated by the caller (members of an in-list array): a
/// multi-key `{"value": 4, "extra": …}` member converts through its
/// `value` member here, because the array position cannot hold a
/// condition object — the member is a leaf candidate, not a nested
/// condition to extract from.
fn condition_number_leaf(v: &Value) -> Option<f64> {
    // A member that is itself a condition object (carries `op` or
    // `name`) is not a leaf candidate even inside an array: extracting
    // its `value` member would resurrect the round-49 regression for
    // nested conditions. It contributes no candidate, so an in-list
    // of only such members demotes to the never marker. The guard
    // runs on EVERY object along the failure-unwrap chain, not just
    // the sole-unwrapped shape: a multi-key wrapper
    // (`{"value": {"op": …, "value": 4}, "extra": …}`) hides the
    // condition object one layer down, and guarding only the outer
    // shape let the chain walk straight through it to the number.
    let mut cur = unwrap_value(v);
    loop {
        match cur {
            // Sole-element array leaf (`[4]`, `[[4]]`,
            // `[{"value": 4}]`): flatten like every other scalar
            // position instead of reading the array as no-value.
            Value::Array(items) if items.len() == 1 => {
                cur = unwrap_value(&items[0]);
            }
            Value::Object(entries) => {
                if entries.iter().any(|(k, _)| k == "op" || k == "name") {
                    return None;
                }
                match entries.iter().rev().find(|(k, _)| k == "value") {
                    Some((_, inner)) => cur = unwrap_value(inner),
                    None => break,
                }
            }
            _ => break,
        }
    }
    match cur {
        Value::Number(n) | Value::BigNumber(n, _) if n.is_finite() => Some(*n),
        Value::Bool(b) => Some(f64::from(*b)),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
        _ => None,
    }
}

fn condition_from_value(name: &str, v: &Value) -> Option<EffectCondition> {
    let v = unwrap_value(v);
    let name = name.trim().to_string();
    if name.is_empty() {
        return None;
    }
    if let Value::Object(_) = v {
        // Comparison-object form: `{ "op": "ge", "value": 4 }`.
        let op_present = get_str(v, "op").is_some_and(|s| !s.trim().is_empty());
        let op_raw = get_str(v, "op").unwrap_or_else(|| "eq".to_string());
        let op = match op_raw.trim().to_ascii_lowercase().as_str() {
            "ge" | ">=" => "ge",
            "gt" | ">" => "gt",
            "le" | "<=" => "le",
            "lt" | "<" => "lt",
            "ne" | "!=" => "ne",
            "in" => "in",
            _ => "eq",
        };
        // A present-but-unusable `value` counts as absent for fallback
        // selection: null, a wrong-typed (non-scalar/object) value, or a
        // non-numeric string must not shadow a usable `condition`
        // spelling. Arrays are usable forms (an empty/all-nonnumeric
        // in-list is the never-matching marker below).
        let usable = |x: &Value| -> bool {
            let x = unwrap_value(x);
            matches!(x, Value::Array(_)) || condition_number(x).is_some()
        };
        let value_v = v
            .get("value")
            .filter(|x| usable(x))
            .or_else(|| v.get("condition").filter(|x| usable(x)))
            .map(unwrap_value);
        let value_v = value_v?;
        if let Value::Array(items) = value_v {
            let values: Vec<f64> = items
                .iter()
                .take(MAX_CONDITION_VALUES)
                .filter_map(condition_number_leaf)
                .collect();
            if values.is_empty() {
                // Empty/all-nonnumeric in-list: never matches (an
                // unsatisfiable marker), instead of dropping the
                // condition so `conditions_met` passes unconditionally.
                return Some(EffectCondition {
                    name,
                    op: "never".to_string(),
                    value: 0.0,
                    values: Vec::new(),
                });
            }
            // An array value keeps the declared op: only `op: "in"` (or an
            // absent op) reads the list as in-list candidates; a declared
            // comparison (`ge`/`le`/…) compares against the first value.
            let field_op = if !op_present || op == "in" { "in" } else { op };
            return Some(EffectCondition {
                name,
                op: field_op.to_string(),
                value: values[0],
                values,
            });
        }
        let value = condition_number(value_v)?;
        return Some(EffectCondition {
            name,
            op: op.to_string(),
            value,
            // Scalar `op: "in"`: the single value is the only candidate.
            values: if op == "in" { vec![value] } else { Vec::new() },
        });
    }
    if let Value::Array(items) = v {
        let values: Vec<f64> = items
            .iter()
            .take(MAX_CONDITION_VALUES)
            .filter_map(condition_number_leaf)
            .collect();
        if values.is_empty() {
            // Empty/all-nonnumeric in-list: never matches (see the
            // comparison-object array arm above).
            return Some(EffectCondition {
                name,
                op: "never".to_string(),
                value: 0.0,
                values: Vec::new(),
            });
        }
        return Some(EffectCondition {
            name,
            op: "in".to_string(),
            value: values[0],
            values,
        });
    }
    let value = condition_number(v)?;
    Some(EffectCondition {
        name,
        op: "eq".to_string(),
        value,
        values: Vec::new(),
    })
}

/// Most conditions one pass/bind/FBO may declare.
const MAX_CONDITIONS: usize = 64;

/// Most entries examined from one condition in-list (`op: "in"` values):
/// an uncapped crafted list would otherwise materialise unbounded.
/// Excess entries are deterministically truncated.
const MAX_CONDITION_VALUES: usize = 4096;

fn parse_conditions(v: &Value) -> Vec<EffectCondition> {
    let out: Vec<EffectCondition> = Vec::new();
    // List entries are ALL kept: conditions AND-match downstream, so a
    // same-name range (`x >= 1` plus `x <= 5` as separate list entries)
    // needs both bounds. Deduplication (last-wins) applies only to
    // duplicate keys within a single JSON object (a Vec-backed object
    // can carry the same key twice), never across list entries.
    let push_plain = |c: Option<EffectCondition>, out: &mut Vec<EffectCondition>| {
        if let Some(c) = c {
            if out.len() < MAX_CONDITIONS {
                out.push(c);
            }
        }
    };
    // Duplicate keys within one object are last-wins even when the
    // later entry is unparseable: the earlier entry is removed
    // regardless (leaving it would let a dead first spelling shadow
    // the winning later key's (failed) condition).
    let push_object_entry = |name: &str,
                             c: Option<EffectCondition>,
                             out: &mut Vec<EffectCondition>,
                             scope_start: usize| {
        let name = name.trim();
        if let Some(pos) = out[scope_start..]
            .iter()
            .position(|e| e.name == name)
            .map(|p| p + scope_start)
        {
            out.remove(pos);
        }
        if let Some(c) = c {
            if out.len() < MAX_CONDITIONS {
                out.push(c);
            }
        }
    };
    // A present-but-unusable `conditions` counts as absent for fallback
    // selection: null or a wrong-typed scalar must not shadow a usable
    // `condition` spelling (only array/object forms are consumed below).
    // A raw object also counts as usable even when its whole-map unwrap
    // collapses to a scalar (`{"value": 5}` is a conditions map with one
    // entry named `value`, not a wrapped scalar): preserve the raw map
    // in that case instead of unwrapping it away.
    let usable = |x: &Value| {
        matches!(x, Value::Object(_))
            || matches!(unwrap_value(x), Value::Array(_) | Value::Object(_))
    };
    // Usability-based selection: a present-but-unparseable `conditions`
    // (empty object/array, all entries failing to parse) must not
    // shadow a usable singular `condition` spelling — try each
    // spelling in preference order and take the first that parses to
    // a non-empty list (a never-matching marker still counts).
    for spelling in ["conditions", "condition"] {
        let Some(selected) = v.get(spelling).filter(|x| usable(x)) else {
            continue;
        };
        let unwrapped = unwrap_value(selected);
        // Raw-first (like the combos fix): a raw object is tried as the
        // conditions map before the unwrapped form, so a sole-`"value"`
        // map whose unwrap yields an array (`{"value": [1, 2]}` — a combo
        // literally named `value` with an in-list) parses as that in-list
        // (or the never-matching marker for an empty/non-numeric list)
        // instead of collapsing to a bare array of scalars. The unwrapped
        // form is the fallback only when the raw map parses to nothing
        // (the binding/wrapper spelling `{"value": {"x": 1}}`).
        // Whole-field failure candidate BEFORE the raw candidate
        // (empty-gated by the candidate loop below, first non-empty
        // parse wins): a multi-key wrapper (`{"value": {…conditions…},
        // "extra": …}`) is preserved by `unwrap_value`, so behind raw
        // its filler entries won over the failure-unwrapped `value`
        // member holding the authored conditions map/list. Raw-first
        // sole-`value` handling below is preserved by the empty-gate:
        // a legit combo literally named `value` (`{"value": [1, 2]}`)
        // has no failure landing distinct from the unwrapped form.
        let failed = failure_value_member_unwrap(unwrapped);
        let mut candidates: Vec<&Value> = Vec::new();
        if matches!(failed, Value::Array(_) | Value::Object(_)) {
            candidates.push(failed);
        }
        if matches!(selected, Value::Object(_))
            && !candidates.iter().any(|c| std::ptr::eq(*c, selected))
        {
            candidates.push(selected);
        }
        if !candidates.iter().any(|c| std::ptr::eq(*c, unwrapped)) {
            candidates.push(unwrapped);
        }
        // A sole-`value` wrapper whose raw map parses to ONLY a spurious
        // `value`-named condition (`{"value": {"x": 1}}` — the wrapper
        // around a conditions map, not a combo literally named `value`)
        // must not win over the unwrapped candidate: hold it as a
        // fallback and try the unwrapped form first. Binding-shaped
        // multi-key wrappers (`{"user": …, "value": […conditions…]}`,
        // `{"script": …, "value": {…}}`) get the same fallback: their
        // raw map parse yields only the spurious `value` entry (the
        // `user`/`script` keys parse to nothing usable), while
        // `unwrap_value` strips to the real conditions list/map.
        let sole_value_wrapper = matches!(selected, Value::Object(entries)
        if !entries.is_empty()
            && entries.iter().any(|(k, _)| k == "value")
            && entries.iter().all(|(k, _)| matches!(
                k.as_str(),
                "value" | "user" | "script" | "scriptproperties"
            )));
        let mut only_value_fallback: Option<Vec<EffectCondition>> = None;
        for raw in candidates.iter() {
            let raw = *raw;
            let mut tmp: Vec<EffectCondition> = Vec::new();
            match raw {
                Value::Array(items) => {
                    // Worklist (order-preserving): an item unwrapping to
                    // an ARRAY (`{"value": [{…}, {…}]}` list entries, or a
                    // bare nested list) recurses into its elements instead
                    // of being dropped — the old object-only branch lost
                    // every condition such an item carried. Depth-capped
                    // so a crafted deeply-nested list fails soft.
                    const MAX_CONDITION_NESTING: usize = 32;
                    let mut stack: Vec<(&Value, usize)> =
                        items.iter().rev().map(|i| (i, 0)).collect();
                    while let Some((raw_item, depth)) = stack.pop() {
                        // Failure-unwrap for wrapper items: a multi-key
                        // `{"value": {…condition…}, "extra": …}` item (or
                        // one whose `value` is a condition list) unwraps
                        // to its member so the condition parses — gated
                        // to unnamed items whose `value` member is an
                        // object/array, so a genuine named condition
                        // (`{"name": "x", "value": 1}`) or a scalar combo
                        // literally named `value` keeps the whole-item
                        // parse below.
                        let item = unwrap_value(raw_item);
                        // Gated failure-unwrap: only MAP-SHAPED inners
                        // unwrap (a conditions map, a named condition,
                        // or a condition list — through sole arrays).
                        // A single comparison spec (`{"op": "ge",
                        // "value": 4}`) is NOT map-shaped: unwrapping
                        // it into the item parse lost the op (the
                        // entries parse read it as a `value`-named
                        // default-eq condition), so such items keep
                        // the whole-item parse where the `value`
                        // entry types by the spec itself.
                        let is_wrapper_item = match item {
                            Value::Object(entries) => {
                                get_str(item, "name").is_none()
                                    && entries
                                        .iter()
                                        .rev()
                                        .find(|(k, _)| k == "value")
                                        .is_some_and(|(_, val)| {
                                            let mut shape = unwrap_value(val);
                                            loop {
                                                match shape {
                                                    Value::Array(items) if items.len() == 1 => {
                                                        shape = unwrap_value(&items[0]);
                                                    }
                                                    _ => break,
                                                }
                                            }
                                            match shape {
                                                Value::Array(_) => true,
                                                Value::Object(spec_entries) => {
                                                    get_str(shape, "name").is_some()
                                                        || !spec_entries.iter().all(|(k, _)| {
                                                            matches!(
                                                                k.as_str(),
                                                                "op" | "value"
                                                                    | "condition"
                                                                    | "name"
                                                            )
                                                        })
                                                }
                                                _ => false,
                                            }
                                        })
                            }
                            _ => false,
                        };
                        let item = if is_wrapper_item {
                            scalar_unwrapped(item)
                        } else {
                            item
                        };
                        if let Value::Array(inner) = item {
                            if depth < MAX_CONDITION_NESTING {
                                for sub in inner.iter().rev() {
                                    stack.push((sub, depth + 1));
                                }
                            }
                            continue;
                        }
                        if let Value::Object(_) = item {
                            let mut named_parsed = false;
                            if let Some(name) = get_str(item, "name") {
                                let before = tmp.len();
                                push_plain(condition_from_value(&name, item), &mut tmp);
                                named_parsed = tmp.len() > before;
                                // Named form with no usable condition of
                                // its own: fall through to the map-entries
                                // parse below instead of dropping the item.
                            }
                            if !named_parsed {
                                if let Value::Object(entries) = item {
                                    let scope_start = tmp.len();
                                    for (k, val) in entries {
                                        push_object_entry(
                                            k,
                                            condition_from_value(k, val),
                                            &mut tmp,
                                            scope_start,
                                        );
                                    }
                                }
                            }
                        }
                        if tmp.len() >= MAX_CONDITIONS {
                            break;
                        }
                    }
                }
                Value::Object(_) => {
                    let named_parsed = if let Some(name) = get_str(raw, "name") {
                        let before = tmp.len();
                        push_plain(condition_from_value(&name, raw), &mut tmp);
                        tmp.len() > before
                    } else {
                        false
                    };
                    if !named_parsed {
                        if let Value::Object(entries) = raw {
                            let scope_start = tmp.len();
                            for (k, val) in entries {
                                push_object_entry(
                                    k,
                                    condition_from_value(k, val),
                                    &mut tmp,
                                    scope_start,
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
            if !tmp.is_empty() {
                // Usability guard: a `value`-named condition carrying
                // an explicit comparison op is a LEGITIMATE condition
                // on a combo literally named `value`
                // (`{"value": {"op": "ge", "value": 4}}`), not the
                // spurious wrapper entry — demoting it promoted the
                // unwrapped parse, which reads the comparison object
                // as entries and silently dropped the op (eq instead
                // of ge). The `never` marker and default-eq forms keep
                // the demotion (wrapper-around-a-list / scalar forms).
                // A NAMED condition object under the `value` key
                // (`{"value": {"name": "BLUR", "op": "ge", "value": 2}}`)
                // is not a legit `value` combo: the raw entry parse
                // names it "value" (spurious) while the unwrapped
                // candidate parses it under its own name — named
                // objects take the never-marker demotion path like
                // the default-eq forms, so the unwrapped parse wins.
                let value_entry_named = matches!(raw, Value::Object(entries)
                if entries
                    .iter()
                    .rev()
                    .find(|(k, _)| k == "value")
                    .is_some_and(|(_, val)| {
                        // Unwrap the entry first: a wrapped named object
                        // (`{"value": {"value": {"name": …}}}` or a
                        // binding wrapper) hides its `name` from a raw
                        // `get_str`.
                        let inner = unwrap_value(val);
                        matches!(inner, Value::Object(_))
                            && get_str(inner, "name").is_some_and(|n| !n.trim().is_empty())
                    }));
                let legit_value_with_op = !value_entry_named
                    && tmp.iter().any(|c| {
                        c.name == "value"
                            && matches!(c.op.as_str(), "ge" | "gt" | "le" | "lt" | "ne" | "in")
                    });
                // Binding-key demotion, generalised from the sole-`value`
                // case: when every raw key is a binding key
                // (`value`/`user`/`script`/`scriptproperties`) and the
                // raw parse yields ONLY conditions named by those keys
                // (the spurious `user` numeric from
                // `{"user": 1, "value": {…}}`, a `script` entry, …), the
                // raw candidate is the wrapper, not the conditions —
                // hold it as fallback and try the unwrapped form. A
                // legit `value` combo carrying an explicit op keeps the
                // raw win (above); with no usable unwrapped form the
                // fallback is returned unchanged below.
                let is_binding_key_name =
                    |n: &str| matches!(n.trim(), "value" | "user" | "script" | "scriptproperties");
                // The demotion applies only to the raw wrapper
                // candidate itself (pointer identity, now that the
                // failure candidate leads the list — index > 0 no
                // longer identifies the unwrapped/failure forms).
                let only_value = sole_value_wrapper
                    && std::ptr::eq(raw, selected)
                    && !tmp.is_empty()
                    && tmp.iter().all(|c| is_binding_key_name(&c.name))
                    && !legit_value_with_op;
                // The unwrapped candidate's `value`-named condition is
                // LEGITIMATE (an entry literally named `value` in the
                // inner map/list the wrapper stripped to): when the
                // unwrapped parse is non-empty with a `value` condition
                // from that inner form, it is usable and must win over
                // the raw wrapper's spurious `value` entry held as the
                // fallback — the fallback demotion applies only to the
                // raw (wrapper) candidate.
                let is_unwrapped_candidate =
                    std::ptr::eq(raw, unwrapped) || std::ptr::eq(raw, failed);
                if !only_value || is_unwrapped_candidate {
                    return tmp;
                }
                if only_value_fallback.is_none() {
                    only_value_fallback = Some(tmp);
                }
            }
        }
        if let Some(f) = only_value_fallback {
            return f;
        }
    }
    out
}

/// `effects/*/effect.json`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EffectFile {
    pub name: String,
    pub fbos: Vec<EffectFboSpec>,
    pub passes: Vec<EffectPassSpec>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EffectFboSpec {
    pub name: String,
    /// Divisor applied to the layer size (default 1).
    pub scale: u32,
    pub format: String,
    /// Absolute pixel width overriding the scaled/fit size, when declared.
    pub width: Option<u32>,
    /// Absolute pixel height overriding the scaled/fit size, when declared.
    pub height: Option<u32>,
    /// Longest-side pixel cap (`fit`): the layer size scales so its longer
    /// side is `fit` pixels (0 = unset, the `scale` divisor applies).
    pub fit: u32,
    /// `unique` targets are per-layer-instance accumulation buffers, not
    /// shared scratch targets.
    pub unique: bool,
    /// Whether a write to this target clears it first (default true, the
    /// long-standing behaviour for every effect pass write).
    pub clear: bool,
    /// Optional `[u0, v0, u1, v1]` sub-rectangle the target is sampled
    /// through, when declared.
    pub uvs: Option<[f32; 4]>,
    /// Conditions gating whether this target is allocated at all.
    pub conditions: Vec<EffectCondition>,
}

impl Default for EffectFboSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            scale: 1,
            format: String::new(),
            width: None,
            height: None,
            fit: 0,
            unique: false,
            clear: true,
            uvs: None,
            conditions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EffectPassSpec {
    pub material: Option<String>,
    pub command: Option<String>,
    pub target: Option<String>,
    pub source: Option<String>,
    pub bind: Vec<EffectBindSlot>,
    /// Conditions gating whether this pass executes.
    pub conditions: Vec<EffectCondition>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EffectBindSlot {
    pub name: String,
    pub index: usize,
    /// Conditions gating whether this bind is applied.
    pub conditions: Vec<EffectCondition>,
}

impl EffectFile {
    pub fn from_json_str(src: &str) -> Result<Self, SceneAssetError> {
        Self::from_json(&Value::parse(src)?)
    }

    pub fn from_json(v: &Value) -> Result<Self, SceneAssetError> {
        let v = unwrap_asset_root(v);
        expect_object(v, "effect")?;
        check_len("effect fbos", get_array(v, "fbos").len(), MAX_EFFECT_FBOS)?;
        check_len(
            "effect passes",
            get_array(v, "passes").len(),
            MAX_EFFECT_PASSES,
        )?;
        let fbos = get_array(v, "fbos")
            .iter()
            .map(|e| EffectFboSpec::from_json(entry_unwrapped(e)))
            .collect::<Result<_, _>>()?;
        let passes = get_array(v, "passes")
            .iter()
            .map(|e| EffectPassSpec::from_json(entry_unwrapped(e)))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            name: get_string_or(v, "name", ""),
            fbos,
            passes,
        })
    }
}

impl EffectFboSpec {
    pub fn from_json(v: &Value) -> Result<Self, SceneAssetError> {
        expect_object(v, "effect fbo")?;
        Ok(Self {
            // Trimmed at declaration: resolver lookups trim the *referenced*
            // name, so an untrimmed declared name never matched.
            name: get_str(v, "name")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or(SceneAssetError::MissingField("effect fbo", "name"))?,
            // A fractional scale is rejected outright (default 1) rather
            // than truncated: silently casting 2.9 to 2 sized the FBO for a
            // divisor the effect never asked for.
            scale: get_number(v, "scale")
                .filter(|n| n.is_finite() && n.fract() == 0.0)
                .map(|n| n.clamp(1.0, MAX_FBO_SCALE as f64) as u32)
                .unwrap_or(1),
            format: get_string_or(v, "format", ""),
            // Absolute sizes / longest-side fit, fractional values rejected
            // like `scale` (a truncated size is a size nobody asked for).
            width: get_number(v, "width")
                .filter(|n| n.is_finite() && n.fract() == 0.0 && *n >= 1.0)
                .map(|n| n.clamp(1.0, 16384.0) as u32),
            height: get_number(v, "height")
                .filter(|n| n.is_finite() && n.fract() == 0.0 && *n >= 1.0)
                .map(|n| n.clamp(1.0, 16384.0) as u32),
            fit: get_number(v, "fit")
                .filter(|n| n.is_finite() && n.fract() == 0.0 && *n >= 0.0)
                .map(|n| n.clamp(0.0, 16384.0) as u32)
                .unwrap_or(0),
            unique: get_bool_loose(v, "unique").unwrap_or(false),
            clear: get_bool_loose(v, "clear").unwrap_or(true),
            uvs: get_uvs(v),
            conditions: parse_conditions(v),
        })
    }
}

impl EffectPassSpec {
    pub fn from_json(v: &Value) -> Result<Self, SceneAssetError> {
        expect_object(v, "effect pass")?;
        check_len(
            "effect pass binds",
            get_array(v, "bind").len(),
            MAX_EFFECT_BINDS,
        )?;
        let bind = get_array(v, "bind")
            .iter()
            .map(|e| EffectBindSlot::from_json(entry_unwrapped(e)))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            material: get_str(v, "material"),
            command: get_str(v, "command"),
            target: get_str(v, "target"),
            source: get_str(v, "source"),
            bind,
            conditions: parse_conditions(v),
        })
    }
}

impl EffectBindSlot {
    pub fn from_json(v: &Value) -> Result<Self, SceneAssetError> {
        expect_object(v, "effect bind")?;
        Ok(Self {
            name: get_str(v, "name")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or(SceneAssetError::MissingField("effect bind", "name"))?,
            // Only `g_Texture0`..`g_Texture7` exist; a larger index would wrap when cast
            // to a `u32` slot downstream and silently bind the wrong texture.
            index: get_number(v, "index")
                .filter(|n| {
                    n.is_finite() && n.fract() == 0.0 && *n >= 0.0 && *n < MAX_TEXTURE_SLOTS as f64
                })
                .map(|n| n as usize)
                .ok_or(SceneAssetError::MissingField("effect bind", "index"))?,
            conditions: parse_conditions(v),
        })
    }
}

/// `materials/*.json`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MaterialFile {
    pub passes: Vec<MaterialPassSpec>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MaterialPassSpec {
    pub shader: String,
    pub blending: String,
    pub depthtest: String,
    pub depthwrite: String,
    pub cullmode: String,
    pub textures: Vec<Option<String>>,
    pub combos: HashMap<String, i32>,
    pub constantshadervalues: HashMap<String, Value>,
}

impl MaterialFile {
    pub fn from_json_str(src: &str) -> Result<Self, SceneAssetError> {
        Self::from_json(&Value::parse(src)?)
    }

    pub fn from_json(v: &Value) -> Result<Self, SceneAssetError> {
        let v = unwrap_asset_root(v);
        expect_object(v, "material")?;
        // Sole-element form (`"passes": {…}` — one pass object instead
        // of a one-element array) reads as that single pass, like the
        // `get_array` lists; a missing/scalar `passes` still errors.
        // Placeholder-gated failure-unwrap: a multi-key
        // `{"value":[…passes…],"extra":…}` passes wrapper unwraps to
        // its list, but a sole-object pass carrying real pass keys
        // (`shader`, `textures`, …) is data at this position and stays
        // a single pass even if it also carries a `value` filler key —
        // the ungated scalar unwrap stole its `value` member instead.
        let pass_source = v
            .get("passes")
            .map(|p| failure_unwrap_gated(p, ASSET_ENTRY_DATA_KEYS))
            .ok_or(SceneAssetError::MissingField("material", "passes"))?;
        // Sole-array flattening (field `[[…]]` and per-entry sole
        // arrays), like the `get_array` lists: a wrapped pass list
        // reads as the passes inside it, not one bogus entry.
        let pass_values: Vec<&Value> = match pass_source {
            Value::Array(items) => flatten_sole_array_items(items.iter().collect()),
            Value::Object(entries) if !entries.is_empty() => {
                flatten_sole_array_items(vec![pass_source])
            }
            _ => {
                return Err(SceneAssetError::MissingField("material", "passes"));
            }
        };
        check_len("material passes", pass_values.len(), MAX_MATERIAL_PASSES)?;
        let passes = pass_values
            .iter()
            .map(|e| MaterialPassSpec::from_json(entry_unwrapped(e)))
            .collect::<Result<_, _>>()?;
        Ok(Self { passes })
    }
}

impl MaterialPassSpec {
    pub fn from_json(v: &Value) -> Result<Self, SceneAssetError> {
        expect_object(v, "material pass")?;
        Ok(Self {
            shader: get_str(v, "shader")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or(SceneAssetError::MissingField("material pass", "shader"))?,
            blending: get_string_or(v, "blending", "normal"),
            depthtest: get_string_or(v, "depthtest", "disabled"),
            depthwrite: get_string_or(v, "depthwrite", "disabled"),
            cullmode: get_string_or(v, "cullmode", "nocull"),
            textures: parse_texture_slots(v),
            combos: parse_combos(v),
            constantshadervalues: parse_constants(v),
        })
    }
}

/// Case-insensitive prefix strip (the remainder keeps its spelling).
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

/// Maps a material texture name to its VFS path: `"bg"` -> `"materials/bg.tex"`. Names that
/// already carry the `.tex` extension or a `materials/` prefix are kept as given.
/// Backslashes normalize to forward slashes and the prefix match is
/// case-insensitive (`Materials\bg`, `materials\bg` are already
/// prefixed; the old exact `materials/` check doubled the prefix and
/// missed in the VFS).
pub fn material_texture_path(name: &str) -> String {
    let trimmed = name
        .trim()
        .trim_start_matches(['/', '\\'])
        .replace('\\', "/");
    let with_dir = if strip_prefix_ci(&trimmed, "materials/").is_some() {
        trimmed.clone()
    } else {
        format!("materials/{trimmed}")
    };
    if with_dir.to_ascii_lowercase().ends_with(".tex") {
        with_dir
    } else {
        format!("{with_dir}.tex")
    }
}

/// Maps a material `shader` name to its two VFS paths: `"genericimage2"` ->
/// `("shaders/genericimage2.vert", "shaders/genericimage2.frag")`.
/// Backslashes normalize to forward slashes and the `shaders/` prefix
/// strip is case-insensitive (`Shaders\foo` does not double-prefix).
pub fn shader_stage_paths(shader: &str) -> (String, String) {
    let normalized = shader
        .trim()
        .trim_start_matches(['/', '\\'])
        .replace('\\', "/");
    let base = strip_prefix_ci(&normalized, "shaders/").unwrap_or(&normalized);
    (
        format!("shaders/{base}.vert"),
        format!("shaders/{base}.frag"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_finite_and_out_of_range_numbers_are_absent() {
        let m = ModelJsonFile::from_json_str(r#"{ "width": "inf", "height": 1e30 }"#).unwrap();
        assert_eq!((m.width, m.height), (None, None));
        let m = ModelJsonFile::from_json_str(r#"{ "width": -5, "height": 480 }"#).unwrap();
        assert_eq!((m.width, m.height), (None, Some(480)));
        let f = EffectFile::from_json_str(r#"{ "fbos": [ { "name": "a", "scale": "inf" } ] }"#)
            .unwrap();
        assert_eq!(f.fbos[0].scale, 1);
    }

    #[test]
    fn oversized_asset_tables_are_rejected() {
        let passes = (0..=MAX_EFFECT_PASSES)
            .map(|_| "{}")
            .collect::<Vec<_>>()
            .join(",");
        let src = format!(r#"{{ "passes": [{passes}] }}"#);
        assert!(matches!(
            EffectFile::from_json_str(&src),
            Err(SceneAssetError::TooManyEntries { .. })
        ));
        let src = format!(
            r#"{{ "passes": [{{ "shader": "s", "textures": [{}] }}] }}"#,
            (0..20).map(|_| "null").collect::<Vec<_>>().join(",")
        );
        let m = MaterialFile::from_json_str(&src).unwrap();
        assert_eq!(m.passes[0].textures.len(), MAX_TEXTURE_SLOTS);
    }

    #[test]
    fn fbo_scale_is_clamped_and_constants_are_capped() {
        let f = EffectFile::from_json_str(r#"{ "fbos": [ { "name": "a", "scale": 100000 } ] }"#)
            .unwrap();
        assert_eq!(f.fbos[0].scale, MAX_FBO_SCALE);
        let f =
            EffectFile::from_json_str(r#"{ "fbos": [ { "name": "a", "scale": 0 } ] }"#).unwrap();
        assert_eq!(f.fbos[0].scale, 1);

        let entries = (0..400)
            .map(|i| format!(r#""k{i}": {i}"#))
            .collect::<Vec<_>>()
            .join(",");
        let huge = "[".to_string() + &"1,".repeat(2000) + "1]";
        let src = format!(
            r#"{{ "passes": [{{ "shader": "s", "constantshadervalues": {{ {entries}, "huge": {huge} }} }}] }}"#
        );
        let m = MaterialFile::from_json_str(&src).unwrap();
        assert!(m.passes[0].constantshadervalues.len() <= MAX_CONSTANT_VALUES);
        assert!(!m.passes[0].constantshadervalues.contains_key("huge"));
        // A single value past the node budget is dropped even under the entry cap.
        let src = format!(
            r#"{{ "passes": [{{ "shader": "s", "constantshadervalues": {{ "huge": {huge}, "ok": 1 }} }}] }}"#
        );
        let m = MaterialFile::from_json_str(&src).unwrap();
        assert!(!m.passes[0].constantshadervalues.contains_key("huge"));
        assert!(m.passes[0].constantshadervalues.contains_key("ok"));
    }

    #[test]
    fn bind_index_outside_texture_slots_is_rejected() {
        let src = r#"{ "passes": [ { "bind": [ { "name": "x", "index": 4294967297 } ] } ] }"#;
        assert!(EffectFile::from_json_str(src).is_err());
        let src = r#"{ "passes": [ { "bind": [ { "name": "x", "index": 7 } ] } ] }"#;
        assert_eq!(
            EffectFile::from_json_str(src).unwrap().passes[0].bind[0].index,
            7
        );
        // A fractional index is rejected, not truncated to a neighbouring slot.
        let src = r#"{ "passes": [ { "bind": [ { "name": "x", "index": 1.5 } ] } ] }"#;
        assert!(EffectFile::from_json_str(src).is_err());
    }

    #[test]
    fn round10_condition_ops_and_fit_cap() {
        // An array value keeps its declared comparison op.
        let c = condition_from_value("X", &Value::parse(r#"{"op":"ge","value":[2,3]}"#).unwrap())
            .unwrap();
        assert_eq!(c.op, "ge");
        assert!(c.matches(5.0));
        assert!(!c.matches(1.0));
        // Scalar `op: "in"` matches equality against its single value.
        let c =
            condition_from_value("X", &Value::parse(r#"{"op":"in","value":4}"#).unwrap()).unwrap();
        assert!(c.matches(4.0));
        assert!(!c.matches(5.0));
        // A hand-built scalar `in` (empty candidate list) also matches equality.
        let manual = EffectCondition {
            name: "X".into(),
            op: "in".into(),
            value: 4.0,
            values: Vec::new(),
        };
        assert!(manual.matches(4.0));
        assert!(!manual.matches(5.0));
        // `fit` is a longest-side cap: scale down only, never upscale.
        let spec = EffectFboSpec {
            fit: 1000,
            ..EffectFboSpec::default()
        };
        assert_eq!(
            crate::effect_chain::fbo_size_for_spec(100, 50, &spec),
            (100, 50)
        );
        let spec = EffectFboSpec {
            fit: 25,
            ..EffectFboSpec::default()
        };
        assert_eq!(
            crate::effect_chain::fbo_size_for_spec(100, 50, &spec),
            (25, 13)
        );
    }

    #[test]
    fn round21_fractional_model_size_is_rejected_not_truncated() {
        let m =
            ModelJsonFile::from_json_str(r#"{"material":"m","width":100.9,"height":50}"#).unwrap();
        assert_eq!(m.width, None, "fractional width must not truncate to 100");
        assert_eq!(m.height, Some(50));
        let m = ModelJsonFile::from_json_str(r#"{"material":"m","width":"200","height":25.0}"#)
            .unwrap();
        assert_eq!(m.width, Some(200));
        assert_eq!(m.height, Some(25));
    }

    #[test]
    fn round22_asset_prefixes_are_case_and_slash_insensitive() {
        // (39) Prefixed names in any case/slash spelling are kept
        // (not doubled); unprefixed names gain the canonical prefix.
        assert_eq!(material_texture_path("bg"), "materials/bg.tex");
        assert_eq!(material_texture_path("Materials/bg"), "Materials/bg.tex");
        assert_eq!(material_texture_path("materials\\bg"), "materials/bg.tex");
        assert_eq!(
            material_texture_path("MATERIALS\\sub\\bg.tex"),
            "MATERIALS/sub/bg.tex"
        );
        assert_eq!(
            material_texture_path("materials2/bg"),
            "materials/materials2/bg.tex"
        );
        assert_eq!(
            shader_stage_paths("Shaders/foo"),
            (
                "shaders/foo.vert".to_string(),
                "shaders/foo.frag".to_string()
            )
        );
        assert_eq!(
            shader_stage_paths("shaders\\foo"),
            (
                "shaders/foo.vert".to_string(),
                "shaders/foo.frag".to_string()
            )
        );
        assert_eq!(
            shader_stage_paths("foo"),
            (
                "shaders/foo.vert".to_string(),
                "shaders/foo.frag".to_string()
            )
        );
    }

    #[test]
    fn fractional_fbo_scale_defaults_to_one() {
        let f =
            EffectFile::from_json_str(r#"{ "fbos": [ { "name": "a", "scale": 2.5 } ] }"#).unwrap();
        assert_eq!(f.fbos[0].scale, 1);
        let f =
            EffectFile::from_json_str(r#"{ "fbos": [ { "name": "a", "scale": 3 } ] }"#).unwrap();
        assert_eq!(f.fbos[0].scale, 3);
    }

    #[test]
    fn round30_parse_conditions_keeps_list_range_bounds() {
        // (16) List entries all keep (AND-match downstream): a
        // same-name ge+le range survives instead of last-wins dedup.
        let v = Value::parse(
            r#"{"conditions":[{"name":"x","op":"ge","value":1},{"name":"x","op":"le","value":5}]}"#,
        )
        .unwrap();
        let out = parse_conditions(&v);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0].op, "ge");
        assert_eq!(out[1].op, "le");
        // Duplicate keys within a single JSON object still dedupe
        // last-wins.
        let v =
            Value::parse(r#"{"conditions":{"x":{"op":"ge","value":1},"x":{"op":"le","value":5}}}"#)
                .unwrap();
        let out = parse_conditions(&v);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].op, "le");
        // Unnamed list-item objects are list entries too: both bounds
        // keep (dedupe scope is the single item object, not the list).
        let v = Value::parse(
            r#"{"conditions":[{"x":{"op":"ge","value":1}},{"x":{"op":"le","value":5}}]}"#,
        )
        .unwrap();
        let out = parse_conditions(&v);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0].op, "ge");
        assert_eq!(out[1].op, "le");
        // Sole-`value` conditions map whose unwrap yields an array
        // (`{"value":[1,2]}`): the raw map is preserved — a combo
        // literally named `value` with an in-list — instead of
        // collapsing to a bare array of scalars (nowhere to land).
        let v = Value::parse(r#"{"conditions":{"value":[1,2]}}"#).unwrap();
        let out = parse_conditions(&v);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].name, "value");
        assert_eq!(out[0].op, "in");
        assert_eq!(out[0].values, vec![1.0, 2.0]);
    }

    #[test]
    fn round34_condition_null_fallbacks_empty_inlists_and_dup_unparseable() {
        // Present-null `conditions` counts as absent: the `condition`
        // spelling is selected instead of an empty (always-met) list.
        let v = Value::parse(r#"{"conditions":null,"condition":{"x":1}}"#).unwrap();
        let out = parse_conditions(&v);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].name, "x");
        // Present-null `value` counts as absent: the `condition`
        // spelling inside a comparison object is selected.
        let c = condition_from_value(
            "x",
            &Value::parse(r#"{"op":"ge","value":null,"condition":4}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(c.op, "ge");
        assert_eq!(c.value, 4.0);
        // Empty / all-nonnumeric in-lists parse to a never-matching
        // condition (not dropped): conditions_met must fail.
        for src in [r#"{"x":[]}"#, r#"{"x":["a",null]}"#] {
            let v = Value::parse(&format!(r#"{{"conditions":{src}}}"#)).unwrap();
            let out = parse_conditions(&v);
            assert_eq!(out.len(), 1, "{src}: {out:?}");
            assert!(!out[0].matches(0.0), "{src}");
            assert!(!out[0].matches(1.0), "{src}");
        }
        let c =
            condition_from_value("x", &Value::parse(r#"{"op":"in","value":[]}"#).unwrap()).unwrap();
        assert!(!c.matches(0.0));
        // Duplicate key whose later entry is unparseable: last-wins
        // removal drops the earlier entry too.
        let v = Value::parse(r#"{"conditions":{"x":1,"x":"abc"}}"#).unwrap();
        let out = parse_conditions(&v);
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn round50_condition_number_no_nested_condition_extraction() {
        // Round-49 regression: condition-object value extraction must
        // not failure-unwrap a nested condition object — the outer
        // `value` here is itself a comparison object, so the usable
        // `condition` spelling wins (ge 4), never the inner value (3).
        let c = condition_from_value(
            "x",
            &Value::parse(r#"{"op":"ge","value":{"op":"lt","value":3},"condition":4}"#).unwrap(),
        )
        .unwrap();
        assert_eq!((c.op.as_str(), c.value), ("ge", 4.0), "{c:?}");
        // Without a fallback spelling the condition is absent, not
        // extracted from the nested object.
        assert!(condition_from_value(
            "x",
            &Value::parse(r#"{"op":"ge","value":{"op":"lt","value":3}}"#).unwrap(),
        )
        .is_none());
        // Array members ARE scalar leaves: a multi-key scalar wrapper
        // member converts through its `value` member.
        let c = condition_from_value(
            "x",
            &Value::parse(r#"{"op":"in","value":[{"value":4,"extra":1},5]}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(c.values, vec![4.0, 5.0], "{c:?}");
        // A named condition object as the only in-list member yields
        // no candidates -> the never marker (demotion), not its value.
        let c = condition_from_value(
            "x",
            &Value::parse(r#"{"op":"in","value":[{"name":"y","op":"ge","value":4}]}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(c.op, "never", "{c:?}");
        assert!(!c.matches(4.0));
    }

    #[test]
    fn round35_wrapped_getters_wrong_typed_fallbacks_and_dup_eviction() {
        // (14) `{value}` wrappers unwrap in the scalar getters; model
        // bools coerce like the scene schema (1 / "true" / "1.0").
        let m = ModelJsonFile::from_json_str(
            r#"{"material":{"value":"m"},"autosize":{"value":true},"fullscreen":1,"solidlayer":"true","passthrough":"1.0","width":{"value":100}}"#,
        )
        .unwrap();
        assert_eq!(m.material, "m");
        assert_eq!(m.autosize, Some(true));
        assert_eq!(m.fullscreen, Some(true));
        assert_eq!(m.solidlayer, Some(true));
        assert_eq!(m.passthrough, Some(true));
        assert_eq!(m.width, Some(100));
        let f = EffectFile::from_json_str(
            r#"{"fbos":[{"name":"a","scale":{"value":2}}],"passes":[{"bind":[{"name":"x","index":{"value":3}}]}]}"#,
        )
        .unwrap();
        assert_eq!(f.fbos[0].scale, 2);
        assert_eq!(f.passes[0].bind[0].index, 3);
        let mat = MaterialFile::from_json_str(r#"{"passes":[{"shader":{"value":"sh"}}]}"#).unwrap();
        assert_eq!(mat.passes[0].shader, "sh");
        // (15) Wrong-typed primaries fall through to the alternate spelling.
        for src in [
            r#"{"conditions":4,"condition":{"x":1}}"#,
            r#"{"conditions":"nope","condition":[{"name":"x","value":2}]}"#,
        ] {
            let v = Value::parse(src).unwrap();
            let out = parse_conditions(&v);
            assert_eq!(out.len(), 1, "{src}: {out:?}");
            assert_eq!(out[0].name, "x", "{src}");
        }
        for src in [
            r#"{"op":"ge","value":{"nested":1},"condition":4}"#,
            r#"{"op":"ge","value":"abc","condition":4}"#,
            r#"{"op":"ge","value":null,"condition":4}"#,
        ] {
            let c = condition_from_value("x", &Value::parse(src).unwrap()).expect("fallback value");
            assert_eq!((c.op.as_str(), c.value), ("ge", 4.0), "{src}");
        }
        // (16) Duplicate keys evict last-wins even when the later entry
        // is unparseable (combos) or over-budget (constants).
        let mat = MaterialFile::from_json_str(
            r#"{"passes":[{"shader":"s","combos":{"A":1,"A":"bad"},"constantshadervalues":{"h":"ok"}}]}"#,
        )
        .unwrap();
        assert!(
            !mat.passes[0].combos.contains_key("A"),
            "{:?}",
            mat.passes[0].combos
        );
        let huge = "[".to_string() + &"1,".repeat(2000) + "1]";
        let src = format!(
            r#"{{"passes":[{{"shader":"s","constantshadervalues":{{"h":"ok","h":{huge}}}}}]}}"#
        );
        let mat = MaterialFile::from_json_str(&src).unwrap();
        assert!(
            !mat.passes[0].constantshadervalues.contains_key("h"),
            "over-budget duplicate must evict the earlier entry"
        );
    }

    #[test]
    fn round40_constants_wrapped_map_and_cap_after_dedup() {
        // (19) Binding-wrapped whole constants map unwraps like combos;
        // a legit constant named `value` (scalar) stays raw.
        let mat = MaterialFile::from_json_str(
            r#"{"passes":[{"shader":"s","constantshadervalues":{"user":"u","value":{"g_Speed":0.5}}}]}"#,
        )
        .unwrap();
        assert_eq!(
            mat.passes[0]
                .constantshadervalues
                .get("g_Speed")
                .and_then(Value::as_f64),
            Some(0.5),
            "{:?}",
            mat.passes[0].constantshadervalues
        );
        let mat = MaterialFile::from_json_str(
            r#"{"passes":[{"shader":"s","constantshadervalues":{"value":1}}]}"#,
        )
        .unwrap();
        assert_eq!(
            mat.passes[0]
                .constantshadervalues
                .get("value")
                .and_then(Value::as_f64),
            Some(1.0)
        );
        // (20) Cap after dedup: 300 raw entries with early duplicates
        // (250 unique) keep every unique key, including later ones
        // past the raw cap position.
        let mut entries = String::new();
        for i in 0..300 {
            if i > 0 {
                entries.push(',');
            }
            // First 100 entries are duplicates of k0..k49 (twice), so a
            // raw take(256) would still fit — use 300 entries where the
            // first 256 contain only 100 unique keys.
            if i < 100 {
                entries.push_str(&format!(r#""k{}":{}"#, i % 50, i));
            } else {
                entries.push_str(&format!(r#""k{}":{}"#, i - 50, i));
            }
        }
        let src =
            format!(r#"{{"passes":[{{"shader":"s","constantshadervalues":{{{entries}}}}}]}}"#);
        let mat = MaterialFile::from_json_str(&src).unwrap();
        let kept = &mat.passes[0].constantshadervalues;
        assert_eq!(kept.len(), 250, "unique keys kept: {}", kept.len());
        assert!(kept.contains_key("k249"), "later unique key kept");
        // Combos likewise: duplicates first, unique later keys kept.
        let src = format!(r#"{{"passes":[{{"shader":"s","combos":{{{entries}}}}}]}}"#);
        let mat = MaterialFile::from_json_str(&src).unwrap();
        assert_eq!(mat.passes[0].combos.len(), 250);
        assert!(mat.passes[0].combos.contains_key("k249"));
    }

    #[test]
    fn round47_sole_array_flatten_field_and_entry() {
        // Field-level sole nested arrays flatten for fbos/passes/bind.
        let f = EffectFile::from_json_str(
            r#"{"fbos":[[{"name":"a"}]],"passes":[[{"bind":[[{"name":"x","index":1}]]}]]}"#,
        )
        .unwrap();
        assert_eq!(f.fbos[0].name, "a");
        assert_eq!(f.passes[0].bind[0].index, 1);
        // Entry-level sole-element arrays unwrap to the entry object.
        let f = EffectFile::from_json_str(
            r#"{"fbos":[[{"name":"a"}],{"name":"b"}],"passes":[{"bind":[[{"name":"x","index":2}],{"name":"y","index":3}]}]}"#,
        )
        .unwrap();
        assert_eq!(f.fbos.len(), 2);
        assert_eq!(f.fbos[0].name, "a");
        assert_eq!(f.fbos[1].name, "b");
        assert_eq!(f.passes[0].bind.len(), 2);
        assert_eq!(f.passes[0].bind[0].index, 2);
        // Material passes flatten at both levels; texture slots too.
        let m = MaterialFile::from_json_str(
            r#"{"passes":[[{"shader":"s","textures":[["bg"],"fg"]}],[{"shader":"t","textures":[["only"]]}]]}"#,
        )
        .unwrap();
        assert_eq!(m.passes.len(), 2);
        assert_eq!(m.passes[0].shader, "s");
        assert_eq!(
            m.passes[0].textures,
            vec![Some("bg".to_string()), Some("fg".to_string())]
        );
        assert_eq!(m.passes[1].shader, "t");
        assert_eq!(m.passes[1].textures, vec![Some("only".to_string())]);
        // A field-level sole nested texture list flattens as a list.
        let m =
            MaterialFile::from_json_str(r#"{"passes":[{"shader":"s","textures":[["bg","fg"]]}]}"#)
                .unwrap();
        assert_eq!(
            m.passes[0].textures,
            vec![Some("bg".to_string()), Some("fg".to_string())]
        );
    }

    #[test]
    fn round48_multi_key_failure_unwrap_and_asset_roots() {
        // Scalar getters: a multi-key `{"value":…,"extra":…}` field
        // failure-unwraps its `value` (authored_convertible parity).
        let m = ModelJsonFile::from_json_str(
            r#"{"material":{"value":" materials/x ","extra":1},"width":{"value":64,"extra":2},"solidlayer":{"value":true,"extra":3}}"#,
        )
        .unwrap();
        assert_eq!(m.material, "materials/x");
        assert_eq!(m.width, Some(64));
        assert_eq!(m.solidlayer, Some(true));
        // get_array whole-field: multi-key wrapper around the list,
        // and a sole-element field holding one.
        let f = EffectFile::from_json_str(
            r#"{"fbos":{"value":[{"name":"a"}],"extra":1},"passes":[{"value":[{"material":"m1"},{"material":"m2"}],"extra":9}]}"#,
        )
        .unwrap();
        assert_eq!(f.fbos.len(), 1);
        assert_eq!(f.fbos[0].name, "a");
        assert_eq!(f.passes.len(), 2);
        let f = EffectFile::from_json_str(
            r#"{"passes":[{"bind":[{"value":[{"name":"x","index":1}],"extra":2}]}]}"#,
        )
        .unwrap();
        assert_eq!(f.passes[0].bind.len(), 1);
        assert_eq!(f.passes[0].bind[0].index, 1);
        // Texture entries + combos entries/whole-map failure-unwrap.
        let m = MaterialFile::from_json_str(
            r#"{"passes":[{"shader":"s","textures":[{"value":"bg","extra":1},null,{"value":"fg","x":2}],
              "combos":{"ON":{"value":true,"extra":1},"N":{"value":3,"extra":3},"bad":{"value":[],"extra":4}}}]}"#,
        )
        .unwrap();
        assert_eq!(
            m.passes[0].textures,
            vec![Some("bg".to_string()), None, Some("fg".to_string())]
        );
        assert_eq!(m.passes[0].combos.get("ON"), Some(&1));
        assert_eq!(m.passes[0].combos.get("N"), Some(&3));
        assert!(!m.passes[0].combos.contains_key("bad"));
        let m = MaterialFile::from_json_str(
            r#"{"passes":[{"shader":"s","combos":{"value":{"WRAPPED":1},"extra":"x"}}]}"#,
        )
        .unwrap();
        assert_eq!(m.passes[0].combos.get("WRAPPED"), Some(&1));
        // Passes whole-field multi-key wrapper (Material path).
        let m = MaterialFile::from_json_str(r#"{"passes":{"value":[{"shader":"s"}],"extra":1}}"#)
            .unwrap();
        assert_eq!(m.passes.len(), 1);
        assert_eq!(m.passes[0].shader, "s");
        // Asset roots: sole-value and sole-array wrappers unwrap.
        let m = ModelJsonFile::from_json_str(r#"{"value":{"material":"mat","width":8}}"#).unwrap();
        assert_eq!(m.material, "mat");
        assert_eq!(m.width, Some(8));
        let m = ModelJsonFile::from_json_str(r#"[{"value":{"material":"mat2"}}]"#).unwrap();
        assert_eq!(m.material, "mat2");
        let f = EffectFile::from_json_str(r#"{"value":{"passes":[{"material":"m"}]}}"#).unwrap();
        assert_eq!(f.passes[0].material.as_deref(), Some("m"));
        let f = EffectFile::from_json_str(r#"[[{"passes":[{"material":"m2"}]}]]"#).unwrap();
        assert_eq!(f.passes[0].material.as_deref(), Some("m2"));
        let m = MaterialFile::from_json_str(r#"[{"passes":[{"shader":"s"}]}]"#).unwrap();
        assert_eq!(m.passes[0].shader, "s");
        // A genuine multi-entry root array still errors.
        assert!(ModelJsonFile::from_json_str(r#"[{"material":"a"},{"material":"b"}]"#).is_err());
    }
}

#[cfg(test)]
mod round52_tests {
    use super::*;

    #[test]
    fn round52_placeholder_gates_keep_real_spec_keys() {
        // Entry with a real `name` key is data, not a wrapper: its
        // `value` member does not win.
        let f = EffectFboSpec::from_json(entry_unwrapped(
            &Value::parse(r#"{"name":"RT","value":{"name":"INNER"}}"#).unwrap(),
        ))
        .unwrap();
        assert_eq!(f.name, "RT");
        // Bare multi-key wrapper (filler only) unwraps to its spec.
        let f = EffectFboSpec::from_json(entry_unwrapped(
            &Value::parse(r#"{"value":{"name":"INNER","scale":2},"extra":1}"#).unwrap(),
        ))
        .unwrap();
        assert_eq!(f.name, "INNER");
        assert_eq!(f.scale, 2);
        // Root with real document keys is kept verbatim.
        let m = ModelJsonFile::from_json_str(
            r#"{"value":{"material":"inner"},"material":"outer","width":8}"#,
        )
        .unwrap();
        assert_eq!(m.material, "outer");
        assert_eq!(m.width, Some(8));
    }

    #[test]
    fn round52_combos_sole_array_x_failure_and_conditions_failure_candidate() {
        // Sole-array × failure: the element is a multi-key wrapper
        // around the combos map.
        let p = MaterialPassSpec::from_json(
            &Value::parse(r#"{"shader":"s","combos":[{"value":{"MASK":1},"extra":9}]}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(p.combos.get("MASK"), Some(&1), "{:?}", p.combos);
        // Failure wrapper whose value is a sole-element array (filler
        // extra is non-numeric, so the raw map parses empty and the
        // empty-gated cross candidate wins).
        let p = MaterialPassSpec::from_json(
            &Value::parse(r#"{"shader":"s","combos":{"value":[{"MASK":2}],"extra":"x"}}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(p.combos.get("MASK"), Some(&2), "{:?}", p.combos);
        // Whole-field failure candidate for conditions (empty-gated):
        // the wrapper's filler entries parse to nothing.
        let f = EffectFboSpec::from_json(
            &Value::parse(r#"{"name":"RT","conditions":{"value":{"BLUR":2},"extra":{"z":0}}}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(f.conditions.len(), 1, "{:?}", f.conditions);
        assert_eq!(f.conditions[0].name, "BLUR");
        assert_eq!(f.conditions[0].value, 2.0);
    }
}

#[cfg(test)]
mod round54_tests {
    use super::*;

    #[test]
    fn round54_scalar_unwrapped_sole_array_step() {
        assert_eq!(
            scalar_unwrapped(&Value::parse(r#"["x"]"#).unwrap()).as_str(),
            Some("x")
        );
        assert_eq!(
            scalar_unwrapped(&Value::parse(r#"[[1]]"#).unwrap()).as_f64(),
            Some(1.0)
        );
        assert_eq!(
            scalar_unwrapped(&Value::parse(r#"{"value":["x"],"extra":1}"#).unwrap()).as_str(),
            Some("x")
        );
        assert_eq!(
            scalar_unwrapped(&Value::parse(r#"[{"value":2}]"#).unwrap()).as_f64(),
            Some(2.0)
        );
        // Multi-element arrays stay arrays (list positions unaffected).
        assert!(matches!(
            scalar_unwrapped(&Value::parse(r#"[1,2]"#).unwrap()),
            Value::Array(_)
        ));
    }

    #[test]
    fn round54_combos_failure_before_raw_numeric_filler() {
        // Numeric filler (`extra: 9`) used to win over the real inner
        // map as a spurious combo; the failure candidate now leads.
        let v = Value::parse(r#"{"combos":{"value":{"MASK":1},"extra":9}}"#).unwrap();
        let combos = parse_combos(&v);
        assert_eq!(combos.get("MASK"), Some(&1), "{combos:?}");
        assert!(!combos.contains_key("extra"), "{combos:?}");
        // A legit combos map (no wrapper) is unaffected.
        let v = Value::parse(r#"{"combos":{"MASK":1,"BLUR":0}}"#).unwrap();
        let combos = parse_combos(&v);
        assert_eq!(combos.get("MASK"), Some(&1));
        assert_eq!(combos.get("BLUR"), Some(&0));
    }

    #[test]
    fn round54_conditions_failure_before_raw_and_gated_items() {
        // Failure candidate before raw: the wrapper's filler entry
        // (`extra` with a numeric value parses as a condition) must
        // not shadow the authored inner map.
        let v = Value::parse(r#"{"conditions":{"value":{"BLUR":2},"extra":9}}"#).unwrap();
        let out = parse_conditions(&v);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].name, "BLUR");
        // Gated item unwrap: an unnamed wrapper item whose value is a
        // single comparison spec keeps the whole-item parse (the
        // `value` entry types by the spec's op, not default-eq).
        let v =
            Value::parse(r#"{"conditions":[{"value":{"op":"ge","value":4},"extra":1}]}"#).unwrap();
        let out = parse_conditions(&v);
        assert!(
            out.iter()
                .any(|c| c.name == "value" && c.op == "ge" && c.value == 4.0),
            "{out:?}"
        );
        // A map-shaped inner still unwraps through the gate.
        let v = Value::parse(r#"{"conditions":[{"value":{"BLUR":3},"extra":1}]}"#).unwrap();
        let out = parse_conditions(&v);
        assert!(
            out.iter().any(|c| c.name == "BLUR" && c.value == 3.0),
            "{out:?}"
        );
    }

    #[test]
    fn round55_condition_leaf_sole_array_and_model_dims_and_constants_gate() {
        // Sole-array leaf members flatten to their scalar.
        let v = Value::parse(r#"{"op":"in","value":[[4],{"value":5},[["6"]]]}"#).unwrap();
        let conds = parse_conditions(
            &Value::parse(r#"{"conditions":[{"X":{"op":"in","value":[[4],[5]]}}]}"#).unwrap(),
        );
        assert!(
            conds
                .iter()
                .any(|c| c.values.contains(&4.0) && c.values.contains(&5.0)),
            "{conds:?}"
        );
        let _ = v;
        assert_eq!(
            condition_number_leaf(&Value::parse("[[7]]").unwrap()),
            Some(7.0)
        );
        assert_eq!(
            condition_number_leaf(&Value::parse("[true]").unwrap()),
            Some(1.0)
        );
        assert_eq!(condition_number_leaf(&Value::parse("[1,2]").unwrap()), None);
        // Model zero dims are absent dims.
        let m = ModelJsonFile::from_json_str(r#"{"material":"m","width":0,"height":64}"#).unwrap();
        assert_eq!(m.width, None);
        assert_eq!(m.height, Some(64));
        // Sole-value constants map: a legit `value` constant with an
        // object payload (and a sibling) is kept verbatim.
        let mat = MaterialFile::from_json_str(
            r#"{"passes":[{"shader":"s","constantshadervalues":{"value":{"nested":1},"g_Speed":0.5}}]}"#,
        )
        .unwrap();
        let c = &mat.passes[0].constantshadervalues;
        assert!(c.contains_key("value"), "{c:?}");
        assert!(c.contains_key("g_Speed"), "{c:?}");
        assert!(!c.contains_key("nested"), "{c:?}");
    }

    #[test]
    fn round56_flatten_sole_array_items_field_level_gate() {
        // Sole genuine spec entry carrying a real spec key (`shader`)
        // plus a `value` array member: the field-level failure
        // unwrap is data-key gated, so the entry stands as the one
        // item instead of flattening into its `value` payload.
        let entry = Value::parse(r#"{"shader":"x","value":[1,2]}"#).unwrap();
        let items = flatten_sole_array_items(vec![&entry]);
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(std::ptr::eq(items[0], &entry));
        // A bare multi-key wrapper (no spec keys) still flattens.
        let wrapped = Value::parse(r#"{"value":[{"shader":"x"}],"extra":1}"#).unwrap();
        let items = flatten_sole_array_items(vec![&wrapped]);
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(items[0].get("shader").is_some(), "{items:?}");
        // Sole nested array still flattens at the field level.
        let nested = Value::parse(r#"[[{"shader":"x"},{"shader":"y"}]]"#).unwrap();
        let nested_inner = match &nested {
            Value::Array(outer) => &outer[0],
            other => panic!("expected array, got {other:?}"),
        };
        let items = flatten_sole_array_items(vec![nested_inner]);
        assert_eq!(items.len(), 2, "{items:?}");
    }
}
