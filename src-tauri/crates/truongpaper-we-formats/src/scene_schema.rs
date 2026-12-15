//! `scene.json` / `effect.json` / `material.json` / `model.json` schema and `project.json`
//! user-property bindings (`UserBoundValue<T>`, spec section 7.1).
//!
//! Any scene property may be a plain value (`"alpha": 1.0`), a user-property binding
//! (`{ "user": "opacity_slider", "value": 1.0 }`), a conditional binding
//! (`{ "user": { "name": "weather_mode", "condition": "2" }, "value": true }`) or a scripted
//! property (`{ "script": "...", "value": "960 540 0" }`). Unknown fields are ignored everywhere.

use glam::{Vec2, Vec3, Vec4};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;

/// Current `project.json` user-property values keyed by property name.
///
/// Values are the raw property values (`true`, `0.5`, `"1 0 0"`, `2`). A full `project.json`
/// property object (`{ "type": "slider", "value": 0.5 }`) is also accepted; its `value` is used.
pub type UserPropertyMap = HashMap<String, serde_json::Value>;

/// Unwraps single-key `{"value": …}` wrapper layers (repeatedly): the
/// shape authored bindings/wrappers take around a scalar field value
/// (`{"value": "2"}`, `{"value": "…()"}`). Multi-key objects are left
/// untouched (a legitimately multi-key object that merely carries a
/// `value` member is data, not a wrapper).
fn unwrap_value_wrapper(mut v: serde_json::Value) -> serde_json::Value {
    loop {
        let inner = match &v {
            serde_json::Value::Object(obj) if obj.len() == 1 => obj.get("value").cloned(),
            _ => None,
        };
        match inner {
            Some(inner) => v = inner,
            None => break,
        }
    }
    v
}

/// Sole-array / sole-`value` layers unwrapped repeatedly in EITHER
/// order (`[["2"]]`, `[{"value": "2"}]`, `{"value": ["2"]}` all reach
/// the scalar): the composition every scalar authored-value path
/// accepts, applied before the multi-key failure unwrap and again on
/// its result (sole-array-after-failure) by the callers below.
fn unwrap_sole_layers(mut v: serde_json::Value) -> serde_json::Value {
    loop {
        let inner = match &v {
            serde_json::Value::Array(arr) if arr.len() == 1 => Some(arr[0].clone()),
            serde_json::Value::Object(obj) if obj.len() == 1 => obj.get("value").cloned(),
            _ => None,
        };
        match inner {
            Some(inner) => v = inner,
            None => return v,
        }
    }
}

/// Alternating failure-unwrap / sole-layer unwrap to a FIXPOINT:
/// `unwrap_sole_layers(failure_value_member_unwrap(v))` applied once
/// misses deeper alternating chains (a failure member that is a
/// sole-array of another multi-key failure wrapper:
/// `{"value":[{"value":…,"extra":…}],"extra":…}` needs
/// failure → sole → failure). Each changing step moves to a strict
/// sub-value of the tree, so the loop terminates; the iteration
/// bound (parsed JSON depth is <128) keeps it formally bounded
/// regardless.
fn unwrap_failure_sole_fixpoint(mut v: serde_json::Value) -> serde_json::Value {
    for _ in 0..128 {
        let next = unwrap_sole_layers(failure_value_member_unwrap(v.clone()));
        if next == v {
            return v;
        }
        v = next;
    }
    v
}

/// Parses a `user` spec with the authored wrapper compositions the
/// other binding paths accept: sole-`value` unwrapping, sole-element
/// array unwrapping, and their composition in either order
/// (`[{"value": "opacity"}]`, `{"value": ["opacity"]}`, nested
/// arrays), then the multi-key `{"value": …, "extra": …}` failure
/// unwrap (on both the sole-unwrapped and the primary form). A
/// primary parse that succeeds is never re-interpreted.
fn parse_user_condition_spec(value: serde_json::Value) -> Option<UserConditionSpec> {
    let primary = unwrap_value_wrapper(value);
    if let Ok(spec) = serde_json::from_value(primary.clone()) {
        return Some(spec);
    }
    let sole = sole_array_unwrap(primary.clone());
    if let Ok(spec) = serde_json::from_value(unwrap_value_wrapper(sole.clone())) {
        return Some(spec);
    }
    if let Ok(spec) = serde_json::from_value(failure_value_member_unwrap(sole.clone())) {
        return Some(spec);
    }
    // Cross composition looped to a fixpoint (sole-array-after-
    // failure, then failure again after that sole layer, …): a
    // multi-key wrapper whose `value` member is a sole-element array
    // of another multi-key wrapper
    // (`{"value":[{"value":"opacity","extra":…}],"extra":…}`) — one
    // failure+sole pass yields the inner multi-key object, which no
    // spec parses; alternating the two unwraps to a fixpoint
    // (bounded) reaches the spec.
    if let Ok(spec) = serde_json::from_value(unwrap_failure_sole_fixpoint(sole)) {
        return Some(spec);
    }
    if let Ok(spec) = serde_json::from_value(failure_value_member_unwrap(primary.clone())) {
        return Some(spec);
    }
    serde_json::from_value(unwrap_failure_sole_fixpoint(primary)).ok()
}

/// `condition` accepts scalar forms, not only strings: `"2"`, `2`, `2.0`, `true`.
/// Numbers/bools are normalized to their string form for `condition_matches`.
fn de_condition<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    // Sole-array layers unwrap like every other authored scalar path
    // (`["2"]`, `[{"value": "2"}]`, `{"value": ["2"]}`), on the primary
    // form and again after the failure unwrap below.
    let v = unwrap_sole_layers(serde_json::Value::deserialize(deserializer)?);
    // Failure-unwrap: a non-scalar here can only be a (multi-key)
    // wrapper object — its `value` member is the authored condition
    // (mirrors `authored_convertible`'s conversion-failure branch).
    let v = match v {
        serde_json::Value::Null
        | serde_json::Value::String(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::Bool(_) => v,
        other => unwrap_failure_sole_fixpoint(other),
    };
    // Only a scalar (or explicit null, handled above as absent) may stand
    // as the condition. A non-scalar that survives the failure-unwrap —
    // an array, an empty object, or an object without a `value` member —
    // FAILS the conditional spec instead of degrading to an
    // unconditional (None) condition: the untagged enum then falls back
    // and the binding resolves to its authored default. Scalar null /
    // absent stays `None` (unconditional) per the existing semantics.
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => Ok(Some(s)),
        serde_json::Value::Number(n) => Ok(Some(n.to_string())),
        serde_json::Value::Bool(b) => Ok(Some(b.to_string())),
        _ => Err(serde::de::Error::custom(
            "conditional condition must be a scalar or null",
        )),
    }
}

/// Conditional `name` accepts the same single-key `{"value": …}` wrapper
/// as `condition` (`{"name": {"value": "weather_mode"}, …}`): unwraps
/// repeatedly, then normalizes scalar forms to their string form. A
/// non-scalar name is a deserialize error (the untagged enum then fails
/// to `None`, exactly like a malformed conditional before).
fn de_condition_name<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::Error as _;
    // Sole-array layers unwrap like `de_condition` (`["weather_mode"]`,
    // `[{"value": "weather_mode"}]`), primary and after failure-unwrap.
    let v = unwrap_sole_layers(serde_json::Value::deserialize(deserializer)?);
    // Failure-unwrap (mirrors `de_condition`): a non-scalar here can
    // only be a (multi-key) wrapper object — retry with its `value`
    // member before failing the conditional.
    let v = match v {
        serde_json::Value::String(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::Bool(_) => v,
        other => unwrap_failure_sole_fixpoint(other),
    };
    match v {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::Bool(b) => Ok(b.to_string()),
        _ => Err(D::Error::custom("conditional name must be a scalar")),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserConditionSpec {
    PropertyName(String),
    Conditional {
        #[serde(deserialize_with = "de_condition_name")]
        name: String,
        #[serde(default, deserialize_with = "de_condition")]
        condition: Option<String>,
    },
}

/// A vector-shaped field (like `padding`) that some scenes store as `"X Y"` and others as a
/// single scalar number applied to every component. Always deserializes to its `"X Y..."`
/// string form so callers can use [`parse_vec2_or`]/[`parse_vec3_or`] on it either way.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(transparent)]
pub struct FlexibleVecString(pub String);

impl<'de> Deserialize<'de> for FlexibleVecString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Text(String),
            Number(f64),
        }
        Ok(Self(match Repr::deserialize(deserializer)? {
            Repr::Text(s) => s,
            // Non-finite numbers become an empty string (defaults apply downstream) instead
            // of the literal `"inf"`/`"NaN"` that later parses back to non-finite floats.
            Repr::Number(n) if n.is_finite() => n.to_string(),
            Repr::Number(_) => String::new(),
        }))
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum UserBoundValue<T> {
    Bound {
        #[serde(default)]
        user: Option<UserConditionSpec>,
        #[serde(default)]
        script: Option<String>,
        #[serde(default)]
        scriptproperties: Option<HashMap<String, serde_json::Value>>,
        value: T,
    },
    Plain(T),
}

/// True when a converted value is a non-finite float poisoned by an out-of-range JSON
/// number (`1e39` into `f32`): serde_json serializes ±inf/NaN floats as `null`, which a
/// legitimate conversion of a non-null input never produces for our value types.
fn is_nonfinite_poison<T: Serialize>(value: &T, original: &serde_json::Value) -> bool {
    matches!(original, serde_json::Value::Number(_))
        && serde_json::to_value(value)
            .map(|j| j.is_null())
            .unwrap_or(false)
}

/// The authored `value` of a binding-shaped object (`user`/`script`
/// plus `value`), if any. A nested binding in a binding's `value`
/// (`{"user":"a","value":{"user":"b","value":50}}`) resolves its
/// authored default by walking this chain — collapsing the inner
/// object straight to the field fallback (the old behaviour) lost
/// the authored 50.
fn binding_authored_value(value: &serde_json::Value) -> Option<&serde_json::Value> {
    let obj = value.as_object()?;
    if obj.contains_key("user") || obj.contains_key("script") {
        obj.get("value")
    } else {
        None
    }
}

fn bound_value_or_depth<T, F>(value: &serde_json::Value, fallback: F, depth: usize) -> T
where
    T: DeserializeOwned + Default + Serialize,
    F: FnOnce() -> T,
{
    // A nested binding object resolves through its authored chain
    // first (bounded: the authored JSON tree is finite, but a depth
    // cap keeps a pathological nesting from recursing unboundedly).
    if depth < 32 {
        if let Some(inner) = binding_authored_value(value) {
            return bound_value_or_depth(inner, fallback, depth + 1);
        }
    }
    // A single-key `{"value": …}` wrapper unwraps BEFORE conversion,
    // regardless of `T`: for `T = Value` the conversion below would
    // otherwise succeed verbatim and keep the wrapper as data, while
    // every other resolution path (`unbound`, `resolve_json_binding`)
    // unwraps value layers to the authored value. Multi-key objects
    // keep the failure-path unwrap below, so a legitimately
    // Value-typed `{"value": …, "other": …}` object is untouched.
    if depth < 32 {
        if let Some(obj) = value.as_object() {
            if obj.len() == 1 {
                if let Some(inner) = obj.get("value") {
                    return bound_value_or_depth(inner, fallback, depth + 1);
                }
            }
        }
    }
    match serde_json::from_value::<T>(value.clone()) {
        Ok(v) if !is_nonfinite_poison(&v, value) => v,
        _ => {
            // Integer-valued floats (`2.0` for an `i32` target) convert
            // through the tolerant-int form instead of the fallback.
            if let Some(v) = int_float_fallback(value) {
                return v;
            }
            // Authored string/bool encodings (`"0.5"` for an `f32`,
            // `"false"`/`0` for a `bool`) convert with the same coercion
            // as the live resolve path instead of the field fallback.
            if let Some(v) = string_scalar_fallback(value) {
                return v;
            }
            // Sole-element array authored scalars (`["0.5"]`,
            // `[{"value": 0.5}]`) unwrap on the failure path too:
            // the primary conversion already failed, so recursing on
            // the sole element (which re-runs the binding/`value`
            // unwraps above) can only recover authored data.
            if depth < 32 {
                let sole = sole_array_unwrap(value.clone());
                if sole != *value {
                    return bound_value_or_depth(&sole, fallback, depth + 1);
                }
            }
            // A wrapper narrower than a full binding (`{"value": …}`)
            // still unwraps one authored layer before the fallback.
            if depth < 32 {
                if let Some(inner) = value.as_object().and_then(|o| o.get("value")) {
                    return bound_value_or_depth(inner, fallback, depth + 1);
                }
            }
            fallback()
        }
    }
}

/// Converts a plain/bound `value` into `T`, falling back to `fallback()` on a
/// wrong-typed or non-finite-poisoned input. Nested bindings in the
/// value resolve recursively through their authored default chain.
fn bound_value_or<T, F>(value: &serde_json::Value, fallback: F) -> T
where
    T: DeserializeOwned + Default + Serialize,
    F: FnOnce() -> T,
{
    bound_value_or_depth(value, fallback, 0)
}

/// Whether `value` converts to `T` through its authored binding
/// chain (no fallback): used by `bound_option`, where a nested
/// binding whose authored default converts must yield `Some`
/// instead of being dropped to `None`, and by `unbound`'s plain
/// path (the `bound_value_or_depth` logic with a `None` fallback:
/// single-key/binding unwraps before conversion, tolerant-int and
/// authored-string coercions, then the multi-key `{"value": …}`
/// failure-unwrap before giving up). No `Default` bound: the
/// fallback is `None`, never `T::default()`.
fn authored_convertible<T>(value: &serde_json::Value, depth: usize) -> Option<T>
where
    T: DeserializeOwned + Serialize,
{
    if depth < 32 {
        if let Some(inner) = binding_authored_value(value) {
            return authored_convertible(inner, depth + 1);
        }
    }
    // Single-key `{"value": …}` unwrap before conversion, mirroring
    // `bound_value_or_depth` (for `T = Value`, conversion alone would
    // keep the wrapper verbatim).
    if depth < 32 {
        if let Some(obj) = value.as_object() {
            if obj.len() == 1 {
                if let Some(inner) = obj.get("value") {
                    return authored_convertible(inner, depth + 1);
                }
            }
        }
    }
    match serde_json::from_value::<T>(value.clone()) {
        Ok(v) if !is_nonfinite_poison(&v, value) => Some(v),
        _ => {
            // Integer-valued floats convert through the tolerant-int
            // form (mirroring `bound_value_or_depth`), so a nested
            // binding authored `2.0` for an `i32` field still counts.
            if let Some(v) = int_float_fallback(value) {
                return Some(v);
            }
            // Authored string/bool encodings count too (mirroring
            // `bound_value_or_depth`'s authored coercion parity).
            if let Some(v) = string_scalar_fallback(value) {
                return Some(v);
            }
            // Sole-element array authored scalars unwrap on the
            // failure path too (mirrors `bound_value_or_depth`).
            if depth < 32 {
                let sole = sole_array_unwrap(value.clone());
                if sole != *value {
                    return authored_convertible(&sole, depth + 1);
                }
            }
            if depth < 32 {
                if let Some(inner) = value.as_object().and_then(|o| o.get("value")) {
                    return authored_convertible(inner, depth + 1);
                }
            }
            None
        }
    }
}

/// Whether an object has a binding shape: a sole-key `{"value": …}`
/// wrapper, or any object carrying `user`/`script` — presence of a
/// binding key decides, unknown extra keys are tolerated (real
/// scenes carry incidental members alongside bindings, and
/// `binding_authored_value` already extracts by presence alone).
/// A multi-key object that merely carries a `value` member (no
/// `user`/`script`) is still legitimate DATA, not a binding: it
/// must be preserved verbatim instead of collapsing to its `value`
/// member.
fn is_binding_object(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    if obj.len() == 1 && obj.contains_key("value") {
        return true;
    }
    obj.contains_key("user") || obj.contains_key("script")
}

/// Parses a bound or plain value, using `fallback()` (the field's own default, or
/// `T::default()` for context-free parses) for null/wrong-typed/non-finite inputs.
fn parse_bound<T, F>(value: serde_json::Value, fallback: F) -> UserBoundValue<T>
where
    T: DeserializeOwned + Default + Serialize,
    F: FnOnce() -> T,
{
    match value {
        serde_json::Value::Null => UserBoundValue::Plain(fallback()),
        serde_json::Value::Object(obj) if is_binding_object(&obj) => {
            UserBoundValue::Bound {
                // `{"value": …}`-wrapped binding fields unwrap first: a
                // wrapped user (`{"user":{"value":"opacity"}}`) is
                // honored and a wrapped script source
                // (`{"script":{"value":"…()"}}`) is collected.
                // `scriptproperties` is NOT unwrapped: a sole `"value"`
                // key there is a script property literally named
                // "value", not a wrapper around the map.
                // Multi-key failure-unwrap (both fields): only when
                // the primary parse of the single-key-unwrapped field
                // fails does a multi-key `{"value": …, "extra": …}`
                // wrapper's `value` member get its turn — a primary
                // parse that succeeds (e.g. a conditional carrying a
                // stray `value` member) is never re-interpreted.
                user: obj.get("user").and_then(|u| {
                    // Sole-array authored specs (`["opacity"]`,
                    // `[{"name": …, "condition": …}]`) unwrap to
                    // their sole element before failing over to the
                    // multi-key value-member retry —
                    // `parse_user_condition_spec` also composes the
                    // sole-array unwrap with `{"value": …}` wrapping
                    // (`[{"value": "opacity"}]`).
                    parse_user_condition_spec(u.clone())
                }),
                script: obj.get("script").and_then(|s| {
                    let unwrapped = unwrap_value_wrapper(s.clone());
                    match unwrapped.as_str() {
                        Some(src) => Some(src.to_string()),
                        None => {
                            let sole = sole_array_unwrap(unwrapped.clone());
                            // Sole-array of value-wrapped script
                            // (`[{"value": "…()"}]`): the failure
                            // unwrap must run on the SOLE element,
                            // not the array (which has no `value`
                            // member to extract).
                            sole.as_str()
                                .map(|src| src.to_string())
                                .or_else(|| {
                                    unwrap_value_wrapper(sole.clone())
                                        .as_str()
                                        .map(|src| src.to_string())
                                })
                                .or_else(|| {
                                    failure_value_member_unwrap(sole.clone())
                                        .as_str()
                                        .map(|src| src.to_string())
                                })
                                // Cross composition (sole-array-after-
                                // failure, mirroring the user leg in
                                // `parse_user_condition_spec`): a multi-key
                                // wrapper whose `value` member is a
                                // sole-element array (`{"value": ["…()"],
                                // "extra": …}`) — the failure unwrap yields
                                // the array, so sole layers unwrap after it.
                                .or_else(|| {
                                    unwrap_failure_sole_fixpoint(sole)
                                        .as_str()
                                        .map(|src| src.to_string())
                                })
                                .or_else(|| {
                                    failure_value_member_unwrap(unwrapped.clone())
                                        .as_str()
                                        .map(|src| src.to_string())
                                })
                                .or_else(|| {
                                    unwrap_failure_sole_fixpoint(unwrapped)
                                        .as_str()
                                        .map(|src| src.to_string())
                                })
                        }
                    }
                }),
                scriptproperties: obj.get("scriptproperties").and_then(|p| {
                    // Sole-array unwrap only (`[{...}]` authored around
                    // the map): a sole `"value"` key inside stays a
                    // literal property name (see the note above).
                    serde_json::from_value(p.clone())
                        .ok()
                        .or_else(|| serde_json::from_value(sole_array_unwrap(p.clone())).ok())
                }),
                value: match obj.get("value") {
                    Some(v) => bound_value_or(v, fallback),
                    None => fallback(),
                },
            }
        }
        other => UserBoundValue::Plain(bound_value_or(&other, fallback)),
    }
}

/// Tolerant deserialization: one malformed bound field (explicit `null`, a binding without
/// `value`, a wrong-typed `value`) falls back to `T::default()` instead of failing the whole
/// scene/effect/material parse. Fields with their own defaults use the per-field
/// `deserialize_with` helpers below so e.g. a null `alpha` yields 1.0, not 0.0.
/// Well-formed bindings parse exactly as before.
impl<'de, T> Deserialize<'de> for UserBoundValue<T>
where
    T: DeserializeOwned + Default + Serialize,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(parse_bound(
            serde_json::Value::deserialize(deserializer)?,
            T::default,
        ))
    }
}

/// Per-field bound deserializer whose fallback is the field's documented default
/// (alpha/brightness 1.0, visible true, origin "0 0 0", scale/color "1 1 1", …),
/// applied to missing-value, null, and wrong-typed inputs alike.
macro_rules! bound_default_field {
    ($name:ident, $t:ty, $def:expr) => {
        fn $name<'de, D>(deserializer: D) -> Result<UserBoundValue<$t>, D::Error>
        where
            D: Deserializer<'de>,
        {
            Ok(parse_bound(
                serde_json::Value::deserialize(deserializer)?,
                || $def,
            ))
        }
    };
}
bound_default_field!(de_bound_visible, bool, true);
bound_default_field!(de_bound_alpha, f32, 1.0);
bound_default_field!(de_bound_zero_vec, String, "0 0 0".to_string());
bound_default_field!(de_bound_one_vec, String, "1 1 1".to_string());

/// `Option<UserBoundValue<T>>` fields: null or a wrong-typed plain value is the field
/// default (`None`), while well-formed bindings/plain values parse as before.
fn bound_option<'de, D, T>(deserializer: D) -> Result<Option<UserBoundValue<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default + Serialize,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(None);
    }
    Ok(match value {
        serde_json::Value::Object(ref obj) if is_binding_object(obj) => {
            // A binding whose `value` is missing, explicit null, or wrong-typed is
            // the field default (`None` for an Option field), not `Some(default)`:
            // callers apply their own defaults for absent fields (alpha 1.0, visible
            // true, …), and `T::default()` (0.0/false/"") would silently replace them.
            match obj.get("value") {
                // A nested binding authored default that converts
                // counts (through its authored chain) instead of
                // dropping the whole field to `None`.
                Some(v) if !v.is_null() => match authored_convertible::<T>(v, 0) {
                    Some(_) => Some(parse_bound(value, T::default)),
                    _ => None,
                },
                _ => None,
            }
        }
        other => authored_convertible::<T>(&other, 0).map(UserBoundValue::Plain),
    })
}

impl<T: Clone> UserBoundValue<T> {
    pub fn default_value(&self) -> &T {
        match self {
            Self::Plain(v) => v,
            Self::Bound { value, .. } => value,
        }
    }

    /// The bound `project.json` property name, if any.
    pub fn user_property_name(&self) -> Option<&str> {
        match self {
            Self::Bound {
                user: Some(UserConditionSpec::PropertyName(name)),
                ..
            }
            | Self::Bound {
                user: Some(UserConditionSpec::Conditional { name, .. }),
                ..
            } => Some(name),
            _ => None,
        }
    }

    /// Instance-level `scriptproperties` stored next to the script, if any.
    pub fn script_properties(&self) -> Option<&HashMap<String, serde_json::Value>> {
        match self {
            Self::Bound {
                scriptproperties: Some(p),
                ..
            } => Some(p),
            _ => None,
        }
    }

    /// The attached SceneScript source, if any.
    pub fn script(&self) -> Option<&str> {
        match self {
            Self::Bound {
                script: Some(s), ..
            } => Some(s),
            _ => None,
        }
    }
}

/// Looks up a user property and unwraps a `project.json` property object to its `value`.
fn user_prop_value<'a>(
    user_props: &'a UserPropertyMap,
    key: &str,
) -> Option<&'a serde_json::Value> {
    let raw = user_props.get(key)?;
    // Unwrap ALL `{"value": …}` layers (a doubly-wrapped property must
    // reach `usable_bound_value` as its scalar inner value, not as an
    // object that then falls back to the binding default).
    let mut cur = raw;
    loop {
        match cur.as_object().and_then(|obj| obj.get("value")) {
            Some(inner) => cur = inner,
            None => return Some(cur),
        }
    }
}

/// Whether a present user value is USABLE as a bound value at all: not
/// null, and not an array/object (a value-less project object reaches
/// here verbatim via `user_prop_value`'s fallback). Array/object values
/// can never satisfy a scalar condition nor coerce to a scalar — they are
/// "no usable value", so conditional bindings must fall back to the
/// binding default exactly like the explicit-null branch (and like the
/// plain-name branches, where coercion/conversion failure already falls
/// back), instead of reading as a definitive condition mismatch.
fn usable_bound_value(value: &serde_json::Value) -> bool {
    !value.is_null()
        && !matches!(
            value,
            serde_json::Value::Array(_) | serde_json::Value::Object(_)
        )
}

/// Whether a property value satisfies a binding `condition` string (a combo value such as `"2"`,
/// or `"1"`/`"true"` for a checked bool). Numbers compare numerically, so `2.0` matches `"2"`.
pub fn condition_matches(actual: &serde_json::Value, condition: &str) -> bool {
    let cond = condition.trim();
    match actual {
        // Numeric strings compare numerically ("2.0" matches condition "2"), so a
        // combo value stored as text does not silently miss its condition.
        serde_json::Value::String(s) => {
            let a = s.trim();
            // Bool-word actuals cross-match bool/numeric condition forms
            // exactly like the Bool branch below (`"true"` matches
            // condition `"1"`/`"1.0"`, `"false"` matches `"0"`).
            let lowered_a = a.to_ascii_lowercase();
            if lowered_a == "true" || lowered_a == "false" {
                let b = lowered_a == "true";
                let lowered = cond.to_ascii_lowercase();
                let truthy = lowered == "true"
                    || lowered
                        .parse::<f64>()
                        .is_ok_and(|v| v.is_finite() && v == 1.0);
                let falsy = lowered == "false"
                    || lowered
                        .parse::<f64>()
                        .is_ok_and(|v| v.is_finite() && v == 0.0);
                return (b && truthy) || (!b && falsy);
            }
            match (a.parse::<f64>(), cond.parse::<f64>()) {
                (Ok(av), Ok(cv)) if av.is_finite() && cv.is_finite() => (av - cv).abs() < 1e-9,
                _ => {
                    // Numeric actual vs bool-word condition (`"1"`/`"1.0"`
                    // vs `"true"`, `"0"` vs `"false"`): mirror the Bool
                    // branch's 1.0/0.0 truthiness forms.
                    let lowered = cond.to_ascii_lowercase();
                    if lowered == "true" || lowered == "false" {
                        if let Ok(av) = a.parse::<f64>() {
                            if av.is_finite() {
                                return (lowered == "true" && av == 1.0)
                                    || (lowered == "false" && av == 0.0);
                            }
                        }
                    }
                    a == cond
                }
            }
        }
        serde_json::Value::Bool(b) => {
            // Accept float-string forms too (`"1.0"`/`"0.0"` arrive via `de_condition`
            // on numeric combo values), plus case-insensitive true/false words.
            let lowered = cond.to_ascii_lowercase();
            let truthy = lowered == "true"
                || lowered
                    .parse::<f64>()
                    .is_ok_and(|v| v.is_finite() && v == 1.0);
            let falsy = lowered == "false"
                || lowered
                    .parse::<f64>()
                    .is_ok_and(|v| v.is_finite() && v == 0.0);
            (*b && truthy) || (!*b && falsy)
        }
        serde_json::Value::Number(n) => match (n.as_f64(), cond.parse::<f64>()) {
            (Some(a), Ok(c)) => (a - c).abs() < 1e-9,
            _ => {
                // Bool-word cross (mirror of the String/Bool branches):
                // numeric 1 matches `"true"`, numeric 0 matches `"false"`.
                let lowered = cond.to_ascii_lowercase();
                if matches!(lowered.as_str(), "true" | "false") {
                    if let Some(a) = n.as_f64() {
                        if a.is_finite() {
                            return (lowered == "true" && a == 1.0)
                                || (lowered == "false" && a == 0.0);
                        }
                    }
                }
                n.to_string() == cond
            }
        },
        other => *other == cond,
    }
}

/// Resolves a raw JSON value that may be a `{ "user": ..., "value": ... }` binding (used for
/// SceneScript `scriptproperties` and particle `instanceoverride` entries). Non-binding values
/// are returned unchanged; a condition binding resolves to `true`/`false` like a bool.
pub fn resolve_json_binding(
    raw: &serde_json::Value,
    user_props: &UserPropertyMap,
) -> serde_json::Value {
    resolve_json_binding_depth(raw, user_props, 0)
}

/// The authored `value` of a wrapper object, only when unwrapping is
/// safe: a single-key `{"value": …}` wrapper, or a script binding
/// (a `script` key present — presence decides, so script bindings
/// carrying unknown extra keys still yield their authored value). A
/// multi-key non-user object that merely carries a `value` member is
/// legitimate data and must not collapse to that member (mirrors the
/// single-key protection in `bound_value_or_depth`). User bindings
/// are excluded: their authored default resolves through the `user`
/// check in `resolve_json_binding_depth`, not this extraction.
fn value_wrapper_inner<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
) -> Option<&'a serde_json::Value> {
    if obj.contains_key("user") {
        return None;
    }
    let value = obj.get("value")?;
    let script_binding_shape = obj.contains_key("script");
    (obj.len() == 1 || script_binding_shape).then_some(value)
}

fn resolve_json_binding_depth(
    raw: &serde_json::Value,
    user_props: &UserPropertyMap,
    depth: usize,
) -> serde_json::Value {
    // Top-level `{"value": …}` / `{"script": …, "value": …}` layers
    // unwrap first (mirroring the nested-default unwrap below and
    // `bound_value_or_depth`'s typed-path unwrap): scriptproperties
    // entries authored that way resolve to their scalar authored
    // value instead of the wrapper object verbatim. A value-wrapped
    // user binding then resolves through the `user` check below.
    {
        let mut unwrapped = raw.clone();
        loop {
            // Sole-element array entries (`[{"user": …, "value": …}]`,
            // `[[{"value": …}]]`) unwrap interleaved with the
            // `{"value": …}` layers: a sole-array entry reaches the
            // `user` check below instead of returning verbatim.
            let sole = sole_array_unwrap(unwrapped.clone());
            let inner = match sole.as_object() {
                Some(o) => value_wrapper_inner(o).cloned(),
                None => None,
            };
            match inner {
                Some(v) => unwrapped = v,
                None => {
                    unwrapped = sole;
                    break;
                }
            }
        }
        if unwrapped != *raw {
            return if depth < 32 {
                resolve_json_binding_depth(&unwrapped, user_props, depth + 1)
            } else {
                unwrapped
            };
        }
    }
    let Some(obj) = raw.as_object().filter(|o| o.contains_key("user")) else {
        return raw.clone();
    };
    // A stored null is "no value" on both sides: a null binding default does not
    // shadow a real default, and a null user-property value falls back to the binding
    // default — aligned with `resolve_bound_*`, where null fails conversion and the
    // bound default wins.
    let default = obj
        .get("value")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    // Unwrap `{"value": …}` layers around the authored default first
    // (mirroring `bound_value_or_depth`/`unwrap_authored_value`): a
    // value-wrapped nested binding must reach the `user` check below
    // instead of being returned verbatim as an object.
    let mut default = default;
    loop {
        // Sole-element array defaults (`[[…]]`, `[{"user": …}]`)
        // unwrap interleaved with the `{"value": …}` layers, mirroring
        // the entry unwrap at the top of this function.
        let sole = sole_array_unwrap(default.clone());
        let inner = match sole.as_object() {
            Some(obj) => value_wrapper_inner(obj).cloned(),
            None => None,
        };
        match inner {
            Some(inner) => default = inner,
            None => {
                default = sole;
                break;
            }
        }
    }
    // A nested binding in the authored default resolves recursively
    // (its own user property wins over ITS authored default, and so
    // on down the finite authored tree) instead of returning the
    // inner binding object verbatim to a scalar conversion.
    let default = if depth < 32 && default.as_object().is_some_and(|o| o.contains_key("user")) {
        resolve_json_binding_depth(&default, user_props, depth + 1)
    } else {
        default
    };
    // Multi-key failure-unwrap: only when the primary parse of the
    // single-key-unwrapped `user` fails does a multi-key
    // `{"value": …, "extra": …}` wrapper's `value` member retry.
    // Sole-array-of-value-wrapped specs compose here too (shared
    // with `parse_bound` via `parse_user_condition_spec`).
    let spec: Option<UserConditionSpec> = obj
        .get("user")
        .and_then(|u| parse_user_condition_spec(u.clone()));
    match spec {
        Some(UserConditionSpec::PropertyName(key))
        | Some(UserConditionSpec::Conditional {
            name: key,
            condition: None,
        }) => user_prop_value(user_props, &key)
            .filter(|v| usable_bound_value(v))
            .cloned()
            .unwrap_or(default),
        Some(UserConditionSpec::Conditional {
            name,
            condition: Some(cond),
        }) => user_prop_value(user_props, &name)
            .filter(|v| usable_bound_value(v))
            .map(|v| serde_json::Value::Bool(condition_matches(v, &cond)))
            .unwrap_or(default),
        None => default,
    }
}

/// Shared bool coercion for bound values: booleans as-is, `"true"`/`"1"`/`"false"`/`"0"`
/// strings, float-form numeric strings (`"1.0"`/`"0.0"` — the forms
/// `condition_matches` accepts for numeric combo values), and numbers by
/// zero/non-zero. Used by every bool resolution branch so encodings
/// are interpreted consistently.
pub fn coerce_bool(value: &serde_json::Value) -> Option<bool> {
    match value {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::String(s) => {
            let t = s.trim().to_ascii_lowercase();
            match t.as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => t
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .map(|v| v != 0.0),
            }
        }
        serde_json::Value::Number(n) => n.as_f64().map(|v| v != 0.0),
        _ => None,
    }
}

/// Authored string/bool coercion parity with the LIVE resolve path
/// (`resolve_bound_value` / `resolve_bound_bool`): an authored default
/// encoded as a numeric string (`alpha: "0.5"`), a fractional string for
/// an `f32` field, or a bool word/number encoding (`visible: "false"`,
/// `visible: 0`, `visible: "1.0"`) converts exactly as the same value
/// arriving from `project.json` would, instead of collapsing to the
/// field fallback. Targets the scalar cannot convert to (a bool word
/// for an `f32`, a number for a `String`, …) simply fail the retry and
/// keep the old behavior; a conversion landing on a non-finite float
/// (`"1e39"` into `f32`) serializes to `null` and is rejected by the
/// same poison guard the live path applies.
fn string_scalar_fallback<T>(value: &serde_json::Value) -> Option<T>
where
    T: DeserializeOwned + Serialize,
{
    let mut converted: Option<T> = None;
    match value {
        serde_json::Value::String(s) => {
            let t = s.trim();
            // JSON-literal parse first (mirrors `resolve_bound_value`):
            // `"0.5"` -> f32, `"false"` -> bool.
            converted = serde_json::from_str::<T>(t).ok();
            if converted.is_none() {
                // Bool words/numbers via the shared bool coercion.
                if let Some(b) = coerce_bool(value) {
                    converted = serde_json::from_value::<T>(serde_json::Value::Bool(b)).ok();
                }
            }
            if converted.is_none() {
                // General numeric strings (fractional forms for float
                // targets the literal parse above already covers, kept
                // for targets whose JSON-text parse differs).
                if let Ok(f) = t.parse::<f64>() {
                    if f.is_finite() {
                        converted = serde_json::Number::from_f64(f).and_then(|n| {
                            serde_json::from_value::<T>(serde_json::Value::Number(n)).ok()
                        });
                    }
                }
            }
        }
        serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            // Numeric/bool encodings for a bool target (`1`, `0`, `0.0`):
            // route through the shared coercion, then convert the bool.
            if let Some(b) = coerce_bool(value) {
                converted = serde_json::from_value::<T>(serde_json::Value::Bool(b)).ok();
            }
        }
        _ => {}
    }
    let converted = converted?;
    let poisoned = serde_json::to_value(&converted)
        .map(|j| j.is_null())
        .unwrap_or(false);
    (!poisoned).then_some(converted)
}

/// Evaluates a UserBoundValue<bool> (such as layer or effect `visible`) against current project.json values
pub fn resolve_bound_bool(bound: &UserBoundValue<bool>, user_props: &UserPropertyMap) -> bool {
    match bound {
        UserBoundValue::Plain(b) => *b,
        UserBoundValue::Bound { user, value, .. } => {
            let Some(user_spec) = user else {
                return *value;
            };
            match user_spec {
                UserConditionSpec::PropertyName(prop_key) => user_prop_value(user_props, prop_key)
                    .and_then(coerce_bool)
                    .unwrap_or(*value),
                UserConditionSpec::Conditional { name, condition } => {
                    // Explicit null is "no value": fall back to the binding default,
                    // aligned with `resolve_bound_value` (null fails conversion there).
                    // Without this, `condition_matches(null, cond)` reads as false and
                    // silently overrides a `true` default.
                    let Some(actual) =
                        user_prop_value(user_props, name).filter(|v| usable_bound_value(v))
                    else {
                        return *value;
                    };
                    if let Some(expected_cond) = condition {
                        condition_matches(actual, expected_cond)
                    } else {
                        coerce_bool(actual).unwrap_or(*value)
                    }
                }
            }
        }
    }
}

/// Resolves any `UserBoundValue<T>` against current `project.json` values.
///
/// The bound property value is used when it deserializes into `T` (numeric strings such as
/// `"0.5"` are also accepted for numeric `T`); otherwise the scene's default `value` is returned.
/// Conditional bindings only affect booleans, so for other types they resolve like a plain
/// property-name binding when no `condition` is set, and to the default otherwise.
pub fn resolve_bound_value<T: Clone + DeserializeOwned + Serialize>(
    bound: &UserBoundValue<T>,
    user_props: &UserPropertyMap,
) -> T {
    let (key, value) = match bound {
        UserBoundValue::Plain(v) => return v.clone(),
        UserBoundValue::Bound {
            user: Some(UserConditionSpec::PropertyName(key)),
            value,
            ..
        }
        | UserBoundValue::Bound {
            user:
                Some(UserConditionSpec::Conditional {
                    name: key,
                    condition: None,
                }),
            value,
            ..
        } => (key, value),
        UserBoundValue::Bound { value, .. } => return value.clone(),
    };
    // Explicit null user value = no value (binding default wins). Filtering here also
    // covers `T = serde_json::Value`, where converting null would otherwise succeed
    // and replace the default with `Value::Null`. Array/object values are
    // likewise "value-less" for every T (the `usable_bound_value` rule the
    // bool/json resolvers already apply): for `T = Value` they would
    // otherwise convert successfully and replace the default wholesale.
    let Some(actual) = user_prop_value(user_props, key).filter(|v| usable_bound_value(v)) else {
        return value.clone();
    };
    // Convert, then guard the RESULT: the overflow check is scoped to numeric
    // conversions (where an out-of-range input becomes ±inf in an f32, caught by
    // `is_nonfinite_poison` / the null-serialization check below) instead of rejecting
    // every value whose text parses beyond f32 range — a `"inf"`/`"1e39"` string is a
    // legitimate String/bound-value result for non-f32 targets, and a finite f64 target
    // keeps `1e39` exactly.
    let converted = serde_json::from_value::<T>(actual.clone())
        .ok()
        .filter(|v| !is_nonfinite_poison(v, actual));
    if let Some(v) = converted {
        return v;
    }
    // Integer-valued floats (`2.0` for an `i32` target) convert through
    // the tolerant-int form instead of the binding default.
    if let Some(v) = int_float_fallback::<T>(actual) {
        return v;
    }
    if let serde_json::Value::String(s) = actual {
        if let Ok(v) = serde_json::from_str::<T>(s.trim()) {
            let poisoned = serde_json::to_value(&v)
                .map(|j| j.is_null())
                .unwrap_or(false);
            if !poisoned {
                return v;
            }
        }
    }
    // Bool encodings the literal parse cannot take (`"0"`/`"1"`/`"1.0"`
    // for a bool target, numeric `0`/`1` likewise) convert through the
    // shared authored coercion, mirroring `resolve_bound_bool`.
    if let Some(v) = string_scalar_fallback::<T>(actual) {
        return v;
    }
    value.clone()
}

/// Splits a Wallpaper Engine vector string (`"0.5 1.0 0"`) into components. Commas are treated
/// as separators; every token keeps its slot — an unparsable or non-finite token yields
/// `NaN` in its slot instead of being dropped (dropping would shift later components
/// into the wrong slots; callers such as `apply_components*` keep the current value
/// for non-finite slots).
pub fn parse_vec_components(raw: &str) -> Vec<f32> {
    raw.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())
                .unwrap_or(f32::NAN)
        })
        .collect()
}

/// Per-slot parsing: each token advances exactly one slot, and an unparsable or non-finite
/// token keeps that slot's default instead of shifting later components into wrong slots
/// (`"960 bogus 0"` -> `(960, default_y, 0)`, not `(960, 0, default_z)`).
fn fill_components<const N: usize>(raw: &str, default: [f32; N]) -> [f32; N] {
    let mut out = default;
    let mut slot = 0usize;
    for token in raw
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
    {
        if slot >= N {
            break;
        }
        if let Ok(v) = token.parse::<f32>() {
            if v.is_finite() {
                out[slot] = v;
            }
        }
        slot += 1;
    }
    out
}

/// Parses `"X Y"`; missing components come from `default`.
pub fn parse_vec2_or(raw: &str, default: Vec2) -> Vec2 {
    Vec2::from_array(fill_components(raw, default.to_array()))
}

/// Parses `"X Y Z"`; missing components come from `default`.
pub fn parse_vec3_or(raw: &str, default: Vec3) -> Vec3 {
    Vec3::from_array(fill_components(raw, default.to_array()))
}

/// Parses `"X Y Z W"`; missing components come from `default` (e.g. alpha for `"R G B"`).
pub fn parse_vec4_or(raw: &str, default: Vec4) -> Vec4 {
    Vec4::from_array(fill_components(raw, default.to_array()))
}

/// Strips leading U+FEFF byte-order marks (repeatedly — a double BOM
/// is accepted just like the renderer's twice-stripped parse):
/// scene/effect/material/model/project files are commonly written with
/// a BOM by Windows editors, and serde_json rejects it at the very
/// first token.
fn strip_bom(json: &str) -> &str {
    json.trim_start_matches('\u{FEFF}')
}

/// Removes U+FEFF byte-order marks in SEPARATOR positions everywhere
/// outside strings (nested objects/arrays included): editors that
/// splice a BOM after a `{`/`[`/`,`/`:` at any depth leave serde_json
/// unable to parse the document at all, and the span salvage below can
/// only keep a member whose raw span re-parses — a FEFF inside a nested
/// separator position (e.g. inside `camera`) survived the top-level
/// span extractor's separator skipping and dropped the whole member.
/// String CONTENTS are untouched (a FEFF inside a string is data).
/// Applied only on the salvage retry path in [`parse_value_first`], so
/// well-formed documents parse exactly as before.
fn strip_feff_outside_strings(text: &str) -> String {
    if !text.contains('\u{FEFF}') {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(text.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        if in_string {
            out.push(bytes[i]);
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
            out.push(b'"');
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"\xEF\xBB\xBF") {
            i += 3;
            continue;
        }
        // Byte-wise copy preserves UTF-8: only ASCII bytes are special
        // above and multi-byte sequences contain none of them.
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// Replaces numeric literals outside strings whose magnitude overflows f64
/// (`1e400`, a 400-digit integer, …) with a clamped finite literal of the
/// same sign. serde_json's `Value` parser rejects out-of-range numbers
/// outright, which would abort the whole document over one bad scalar;
/// per-field tolerant deserializers then map the clamped huge value to
/// their field default exactly as they map any other oversized value.
fn clamp_out_of_range_numbers(json: &str) -> String {
    let bytes = json.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(json.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b'"');
            i += 1;
            continue;
        }
        let starts_number = b.is_ascii_digit()
            || (b == b'-' && bytes.get(i + 1).is_some_and(|n| n.is_ascii_digit()));
        if !starts_number {
            // Byte-wise copy preserves UTF-8: only ASCII bytes are special
            // above and multi-byte sequences contain none of them.
            out.push(b);
            i += 1;
            continue;
        }
        let mut j = i;
        if bytes[j] == b'-' {
            j += 1;
        }
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'.' {
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
        }
        if j < bytes.len() && (bytes[j] == b'e' || bytes[j] == b'E') {
            let mut k = j + 1;
            if k < bytes.len() && (bytes[k] == b'+' || bytes[k] == b'-') {
                k += 1;
            }
            if k < bytes.len() && bytes[k].is_ascii_digit() {
                j = k;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
            }
        }
        let token = &json[i..j];
        match token.parse::<f64>() {
            Ok(v) if v.is_finite() => out.extend_from_slice(token.as_bytes()),
            _ => out.extend_from_slice(if token.starts_with('-') {
                b"-1e308"
            } else {
                b"1e308"
            }),
        }
        i = j;
    }
    String::from_utf8(out).unwrap_or_else(|_| json.to_string())
}

/// Raw `(key, value)` spans of a top-level JSON object, string- and
/// nesting-aware (iterative, no recursion). `None` when the text is not a
/// well-formed-enough object for span extraction.
fn top_level_object_members(json: &str) -> Option<Vec<(&str, &str)>> {
    let bytes = json.as_bytes();
    // Separator positions may carry stray U+FEFF byte-order marks
    // (before a key, after `{`/`commas`, in the key–colon gap): skip
    // BOM sequences alongside whitespace so span extraction does not
    // fail the whole member over one editor-inserted BOM.
    let skip_ws = |mut i: usize| {
        loop {
            if i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if bytes[i..].starts_with(b"\xEF\xBB\xBF") {
                i += 3;
                continue;
            }
            break;
        }
        i
    };
    // Scans a string starting at `start` (the opening quote); returns the
    // index just past the closing quote.
    let scan_string = |start: usize| -> Option<usize> {
        let mut i = start + 1;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            i += 1;
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                return Some(i);
            }
        }
        None
    };
    // Only JSON whitespace may follow the first object's closing brace:
    // the fallback extraction must not salvage a document that carries
    // trailing garbage (a second payload) behind a valid first object.
    // A legit trailing newline (or CR/LF) is whitespace and passes.
    let trailing_is_whitespace = |from: usize| {
        let mut idx = from;
        while idx < bytes.len() {
            if bytes[idx..].starts_with(b"\xEF\xBB\xBF") {
                idx += 3;
                continue;
            }
            if !matches!(bytes[idx], b' ' | b'\t' | b'\n' | b'\r') {
                return false;
            }
            idx += 1;
        }
        true
    };
    let mut i = skip_ws(0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    let mut members = Vec::new();
    loop {
        i = skip_ws(i);
        match bytes.get(i) {
            Some(b'}') => return trailing_is_whitespace(i + 1).then_some(members),
            Some(b'"') => {}
            _ => return None,
        }
        let key_end = scan_string(i)?;
        let key = &json[i..key_end];
        i = skip_ws(key_end);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(i + 1);
        let value_start = i;
        // Scan one value: strings are skipped wholesale; bracket depth is a
        // plain counter (the kept-member re-parse validates balance).
        let mut depth = 0usize;
        let mut value_end = None;
        while i < bytes.len() {
            match bytes[i] {
                b'"' => {
                    i = scan_string(i)?;
                }
                b'{' | b'[' => {
                    depth += 1;
                    i += 1;
                }
                b'}' | b']' => {
                    if depth == 0 {
                        value_end = Some(i);
                        break;
                    }
                    depth -= 1;
                    i += 1;
                }
                b',' if depth == 0 => {
                    value_end = Some(i);
                    break;
                }
                _ => i += 1,
            }
        }
        let value_end = value_end.or((i >= bytes.len()).then_some(i))?;
        let mut raw_value = json[value_start..value_end].trim();
        // Alternate FEFF/whitespace trailing trims until stable
        // (mirroring the renderer's salvage loop): a BOM-ws-BOM tail
        // (`123<BOM> <BOM>`) needs a second pass — the first FEFF trim
        // exposes whitespace whose trim in turn exposes the earlier
        // BOM, which a single pass retained.
        loop {
            let next = raw_value.trim_end_matches('\u{FEFF}').trim_end();
            if next.len() == raw_value.len() {
                break;
            }
            raw_value = next;
        }
        members.push((key, raw_value));
        i = skip_ws(value_end);
        match bytes.get(i) {
            Some(b',') => i += 1,
            Some(b'}') => return trailing_is_whitespace(i + 1).then_some(members),
            _ => return None,
        }
    }
}

/// Shared `parse_*` core: BOM-stripped, Value-first (duplicate keys
/// last-wins at every level, unlike a direct struct parse). On a `Value`
/// failure it retries with out-of-f64-range number literals clamped, then
/// — for failures clamping cannot fix (serde_json's nesting-depth cap) —
/// drops top-level members whose own value does not parse and retries
/// with the survivors, so one pathological field takes its field default
/// instead of aborting the document. Residual cap: a value nested deeper
/// than serde_json's limit INSIDE a kept member still drops that whole
/// top-level member; the document parses only if the root is an object
/// whose members can be span-extracted.

/// Replace unpaired-surrogate `\uXXXX` escapes with `\uFFFD` (in-string
/// aware), matching the renderer lenient parser: serde_json rejects such
/// escapes outright, which would drop the whole containing member from
/// typed parses while the raw tree keeps it.
fn sanitize_unpaired_surrogates(text: &str) -> String {
    let bytes = text.as_bytes();
    let hex4 = |at: usize| -> Option<u32> {
        let s = text.get(at..at + 4)?;
        s.bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| u32::from_str_radix(s, 16).ok())
            .flatten()
    };
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if !in_string {
            let ch_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            out.push_str(&text[i..i + ch_len]);
            if b == b'"' {
                in_string = true;
            }
            i += ch_len;
            continue;
        }
        if b == b'\\' && bytes.get(i + 1) == Some(&b'u') {
            if let Some(cp) = hex4(i + 2) {
                let escape = &text[i..i + 6];
                if (0xD800..0xDC00).contains(&cp) {
                    let paired = bytes.get(i + 6) == Some(&b'\\')
                        && bytes.get(i + 7) == Some(&b'u')
                        && hex4(i + 8).is_some_and(|lo| (0xDC00..0xE000).contains(&lo));
                    if paired {
                        out.push_str(escape);
                        out.push_str(&text[i + 6..i + 12]);
                        i += 12;
                    } else {
                        out.push_str("\\uFFFD");
                        i += 6;
                    }
                    continue;
                }
                if (0xDC00..0xE000).contains(&cp) {
                    out.push_str("\\uFFFD");
                    i += 6;
                    continue;
                }
                out.push_str(escape);
                i += 6;
                continue;
            }
        }
        let ch_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        let ch = &text[i..i + ch_len];
        out.push_str(ch);
        if b == b'"' {
            in_string = false;
        }
        i += ch_len;
        if b == b'\\' && i < bytes.len() {
            let esc_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            out.push_str(&text[i..i + esc_len]);
            i += esc_len;
        }
    }
    out
}

/// Root sole-`value`/sole-array unwrap candidate (mirrors the
/// renderer's `sole_entry_unwrapped`): repeatedly strip a sole-`"value"`
/// wrapper (via [`unwrap_authored_value`]) and a sole-element array
/// wrapper whose sole element unwraps to an object/array — including
/// the multi-key failure-unwrap of that sole element
/// ([`failure_value_member_unwrap`] after the sole-array step, still
/// Object/Array-guarded). The failure-unwrap after a sole-array step is
/// placeholder-gated against `T` (same gate as
/// [`failure_unwrap_tolerant_entry`] / the multi-key branches in
/// [`from_value_root`] and [`null_as_default`]): it is taken only when
/// the sole element itself fails to convert to `T` or converts to
/// exactly `T`'s placeholder/default result — a sole element carrying
/// real `T` data beside its `value` member (a root/section field, a
/// map entry literally named `value` with siblings) is DATA, and the
/// sole-array unwrap yields the element itself, not its `value`
/// member. Returns the candidate plus whether any sole-`value` step
/// was taken (the masking check in [`from_value_root`] only applies to
/// those).
fn sole_root_unwrapped<T>(mut v: serde_json::Value) -> (serde_json::Value, bool)
where
    T: DeserializeOwned + Serialize,
{
    let mut had_value_step = false;
    loop {
        let unwrapped = unwrap_authored_value(v.clone());
        if unwrapped != v {
            had_value_step = true;
            v = unwrapped;
            continue;
        }
        if let serde_json::Value::Array(arr) = &v {
            if arr.len() == 1 {
                // Sole-value-map-is-data gate: when the sole element's
                // sole-`value` strip would collapse a map that `T`
                // itself consumes as data (its serialization still
                // carries a `value` key — a map entry or struct field
                // literally named `value`, mirroring the masking
                // checks in `from_value_root`/`null_as_default`), the
                // element IS the candidate: return it verbatim instead
                // of unwrapping to its inner scalar/object (which the
                // Object/Array guard below would reject anyway, losing
                // the sole-array unwrap entirely).
                let elem = arr[0].clone();
                let authored = unwrap_authored_value(elem.clone());
                if authored != elem
                    && matches!(
                        serde_json::from_value::<T>(elem.clone()),
                        Ok(parsed)
                            if serde_json::to_value(&parsed).is_ok_and(|serialized| matches!(
                                serialized,
                                serde_json::Value::Object(ref obj) if obj.contains_key("value")
                            ))
                    )
                {
                    return (elem, had_value_step);
                }
                // Failure-unwrap after the sole-array step: a sole
                // element that is a multi-key `{"value": …, "extra": …}`
                // wrapper unwraps to its `value` member (the authored
                // candidate), mirroring the sole-array-after-failure
                // compositions in the scalar paths — placeholder-gated
                // against `T` (see the fn doc): only a sole element
                // whose own parse fails or yields exactly the
                // placeholder result may collapse to its `value`
                // member; a sole element carrying real `T` data beside
                // `value` unwraps (sole-array) to itself. The
                // Object/Array acceptance guard still applies on the
                // result: a failure-unwrap to a scalar keeps the
                // authored form, so a legitimately sole-element array
                // of scalars (or a sole-`"value"` data map with a
                // scalar member) is never collapsed here.
                let failure = failure_value_member_unwrap(authored.clone());
                let placeholder_or_err = match serde_json::from_value::<T>(authored.clone()) {
                    Ok(parsed) => serde_json::to_value(&parsed)
                        .is_ok_and(|serialized| serialized_is_placeholder::<T>(&serialized)),
                    Err(_) => true,
                };
                let inner = if placeholder_or_err
                    && matches!(
                        failure,
                        serde_json::Value::Object(_) | serde_json::Value::Array(_)
                    ) {
                    failure
                } else {
                    authored
                };
                if matches!(
                    inner,
                    serde_json::Value::Object(_) | serde_json::Value::Array(_)
                ) {
                    v = inner;
                    continue;
                }
            }
        }
        return (v, had_value_step);
    }
}

/// Whether `serialized` is exactly the all-default result for `T`,
/// probed by parsing `{}` as `T` and re-serializing (the placeholder
/// probe [`failure_unwrap_tolerant_entry`] applies via `T::default()`,
/// for targets with no `Default` bound like the root document types:
/// a `{}` parse IS their all-default result). Types that cannot parse
/// `{}` at all have no placeholder result (`false`).
fn serialized_is_placeholder<T>(serialized: &serde_json::Value) -> bool
where
    T: DeserializeOwned + Serialize,
{
    serde_json::from_value::<T>(serde_json::json!({}))
        .ok()
        .and_then(|default| serde_json::to_value(&default).ok())
        .is_some_and(|default_json| default_json == *serialized)
}

/// Repeated sole-element array unwrap (`[{...}]`, `[[{...}]]`): a
/// whole-field/value authored as a one-element array unwraps to its
/// sole element. Sole-`value` objects are NOT unwrapped here — callers
/// use this only where a sole-`"value"`-key map is data, not a wrapper.
fn sole_array_unwrap(mut v: serde_json::Value) -> serde_json::Value {
    loop {
        match v {
            serde_json::Value::Array(arr) if arr.len() == 1 => {
                v = arr.into_iter().next().unwrap_or(serde_json::Value::Null);
            }
            other => return other,
        }
    }
}

/// Value-first conversion with root sole-array/sole-value unwrapping:
/// a document authored as `[{…}]` or `{"value": {…}}` (repeatedly)
/// converts to `T` from its sole inner value instead of failing — or,
/// for sole-`value`, silently succeeding with all-default fields. The
/// original value is tried first EXCEPT that a sole-`value` unwrap
/// whose original parse serializes WITHOUT a `value` key is a wrapper,
/// not data (mirrors [`null_as_default`]'s sole-`"value"` map guard):
/// a map/struct field literally named `value` keeps the original.
fn from_value_root<T>(value: serde_json::Value) -> serde_json::Result<T>
where
    T: DeserializeOwned + Serialize,
{
    let (candidate, had_value_step) = sole_root_unwrapped::<T>(value.clone());
    if candidate == value {
        // Multi-key root wrapper (`{"value": {…}, "extra": …}`): the
        // sole/binding unwrap above leaves it untouched, and parsing it
        // as `T` would silently succeed with ignored unknown keys —
        // the failure-unwrap candidate gets its turn, masked exactly
        // like the sole-`value` case below (an original parse whose
        // serialization carries a `value` key is data, not a wrapper).
        let failure_candidate =
            sole_root_unwrapped::<T>(failure_value_member_unwrap(value.clone())).0;
        if failure_candidate != value {
            if let Ok(orig) = serde_json::from_value::<T>(value.clone()) {
                // Gate (same as `failure_unwrap_tolerant_entry`): the
                // failure-unwrap gets its turn ONLY when the primary
                // parse failed (handled below) or yielded exactly the
                // placeholder/default result — a primary parse that
                // consumed real non-default data (the wrapper's other
                // keys are `T` fields) is data and is kept verbatim.
                let placeholder = match serde_json::to_value(&orig) {
                    Ok(serialized) => {
                        if matches!(serialized, serde_json::Value::Object(ref obj) if obj.contains_key("value"))
                        {
                            return Ok(orig);
                        }
                        serialized_is_placeholder::<T>(&serialized)
                    }
                    Err(_) => false,
                };
                if !placeholder {
                    return Ok(orig);
                }
                if let Ok(converted) = serde_json::from_value::<T>(failure_candidate) {
                    return Ok(converted);
                }
                return Ok(orig);
            }
            if let Ok(converted) = serde_json::from_value::<T>(failure_candidate) {
                return Ok(converted);
            }
        }
        return serde_json::from_value(value);
    }
    if had_value_step {
        if let Ok(orig) = serde_json::from_value::<T>(value.clone()) {
            if let Ok(serialized) = serde_json::to_value(&orig) {
                if matches!(serialized, serde_json::Value::Object(ref obj) if obj.contains_key("value"))
                {
                    return Ok(orig);
                }
            }
        }
        return match serde_json::from_value::<T>(candidate) {
            Ok(converted) => Ok(converted),
            Err(_) => serde_json::from_value(value),
        };
    }
    // Sole-array only: a genuine array root for `T` (a Vec) keeps the
    // original; the unwrapped candidate is only the fallback — with
    // the same placeholder gate as the multi-key branch above: a
    // struct `T` also parses a sole-element array in SEQ form (the
    // element read as the first field, the rest defaulted), which can
    // "succeed" as exactly the placeholder result while the unwrapped
    // candidate carries the real document. Only a placeholder original
    // lets a non-placeholder candidate win; a genuine array root (Vec)
    // has no `{}` placeholder probe and always keeps the original.
    match serde_json::from_value::<T>(value.clone()) {
        Ok(converted) => {
            let orig_placeholder = serde_json::to_value(&converted)
                .is_ok_and(|serialized| serialized_is_placeholder::<T>(&serialized));
            if orig_placeholder {
                if let Ok(cand) = serde_json::from_value::<T>(candidate.clone()) {
                    let cand_placeholder = serde_json::to_value(&cand)
                        .is_ok_and(|serialized| serialized_is_placeholder::<T>(&serialized));
                    if !cand_placeholder {
                        return Ok(cand);
                    }
                }
            }
            Ok(converted)
        }
        Err(err) => serde_json::from_value::<T>(candidate).map_err(|_| err),
    }
}

fn parse_value_first<T>(json: &str) -> serde_json::Result<T>
where
    T: DeserializeOwned + Serialize,
{
    let text = strip_bom(json);
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value) => from_value_root(value),
        Err(_) => {
            // Separator-position FEFFs are stripped on this salvage path
            // (outside strings only), so nested separator BOMs neither
            // fail the retry parse nor drop their containing member in
            // span extraction (see `strip_feff_outside_strings`).
            let clamped = strip_feff_outside_strings(&sanitize_unpaired_surrogates(
                &clamp_out_of_range_numbers(text),
            ));
            let value_err = serde_json::from_str::<serde_json::Value>(&clamped);
            match value_err {
                Ok(value) => from_value_root(value),
                Err(err) => {
                    if let Some(members) = top_level_object_members(&clamped) {
                        // Last-wins duplicate accounting: only the LAST span
                        // for a key decides the outcome. If that last span
                        // is dropped below, the earlier duplicate is dropped
                        // with it (the field takes its default) instead of
                        // resurfacing as the winning value.
                        // Duplicate accounting by DECODED key string:
                        // `"a"` and `"\u0061"` are the same key to the
                        // assembled Value parse (last-wins), so the raw
                        // spans must not be treated as distinct keys — an
                        // earlier differently-spelled duplicate would
                        // otherwise resurface when the last span drops.
                        let decoded_key = |key: &str| -> String {
                            serde_json::from_str::<String>(key).unwrap_or_else(|_| key.to_string())
                        };
                        let mut last_span: std::collections::HashMap<String, usize> =
                            std::collections::HashMap::new();
                        for (idx, (key, _)) in members.iter().enumerate() {
                            last_span.insert(decoded_key(key), idx);
                        }
                        let mut kept = String::from("{");
                        let mut first = true;
                        for (idx, (key, raw)) in members.iter().enumerate() {
                            if last_span.get(&decoded_key(key)) != Some(&idx) {
                                continue;
                            }
                            // Assembled-form probe: validate the member in
                            // the shape it will be assembled (`{key:raw}`,
                            // additionally array-wrapped for depth margin)
                            // — a `[raw]`-only probe misses failures that
                            // only the assembled form hits (an invalid key
                            // escape, or depth counted from the member
                            // object), which would then poison the whole
                            // assembled parse and lose every survivor.
                            let wrapped = format!("[{{{key}:{raw}}}]");
                            // Depth retry: the wrapped probe adds two
                            // container levels (array + member object),
                            // so a legal deep member fails it on
                            // serde_json's recursion limit alone and
                            // would be dropped. When the wrapped probe
                            // fails but the raw span parses alone, the
                            // key is a valid JSON string, and the
                            // assembled depth (root object + raw depth)
                            // is within the limit (<= 127: an assembled
                            // depth of 128 already trips the parser),
                            // keep the member — the final assembled
                            // parse re-judges it.
                            let raw_depth = {
                                let mut depth = 0usize;
                                let mut max_depth = 0usize;
                                let mut in_str = false;
                                let mut escaped = false;
                                for b in raw.bytes() {
                                    if in_str {
                                        if escaped {
                                            escaped = false;
                                        } else if b == b'\\' {
                                            escaped = true;
                                        } else if b == b'"' {
                                            in_str = false;
                                        }
                                        continue;
                                    }
                                    match b {
                                        b'"' => in_str = true,
                                        b'{' | b'[' => {
                                            depth += 1;
                                            max_depth = max_depth.max(depth);
                                        }
                                        b'}' | b']' => depth = depth.saturating_sub(1),
                                        _ => {}
                                    }
                                }
                                max_depth
                            };
                            let keep_member = serde_json::from_str::<serde_json::Value>(&wrapped)
                                .is_ok()
                                || (serde_json::from_str::<String>(key).is_ok()
                                    && raw_depth + 1 <= 127
                                    && serde_json::from_str::<serde_json::Value>(raw).is_ok());
                            if keep_member {
                                if !first {
                                    kept.push(',');
                                }
                                first = false;
                                kept.push_str(key);
                                kept.push(':');
                                kept.push_str(raw);
                            }
                        }
                        kept.push('}');
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&kept) {
                            return from_value_root(value);
                        }
                    }
                    Err(err)
                }
            }
        }
    }
}

/// Parses a `scene.json` document. The document goes through `Value` first so
/// duplicate ROOT keys are last-wins (the `Value` map keeps the last occurrence),
/// exactly like nested sections — deserializing the struct directly would abort
/// the whole scene on the first duplicated root key.
pub fn parse_scene_json(json: &str) -> serde_json::Result<SceneFile> {
    parse_value_first(json)
}

/// Parses an effect descriptor document (`effect.json`), Value-first exactly like
/// [`parse_scene_json`] so duplicate keys are last-wins at every level instead of
/// aborting the whole file on the first duplicated key.
pub fn parse_effect_json(json: &str) -> serde_json::Result<EffectFile> {
    parse_value_first(json)
}

/// Parses a material descriptor document (`.json`), Value-first like
/// [`parse_scene_json`] (duplicate keys last-wins).
pub fn parse_material_json(json: &str) -> serde_json::Result<MaterialFile> {
    parse_value_first(json)
}

/// Parses a model descriptor document (`model.json`), Value-first like
/// [`parse_scene_json`] (duplicate keys last-wins).
pub fn parse_model_json(json: &str) -> serde_json::Result<ModelJsonFile> {
    parse_value_first(json)
}

/// Parses a JSON object of user-property values into a [`UserPropertyMap`],
/// Value-first like [`parse_scene_json`] (duplicate keys last-wins, a
/// leading BOM tolerated, out-of-range numbers clamped to the same
/// defaults the value deserializers apply to oversized values).
pub fn parse_user_properties(json: &str) -> serde_json::Result<UserPropertyMap> {
    parse_value_first(json)
}

/// Unwraps binding `value` layers repeatedly (`{"value":{"value":…}}`,
/// nested `{"user":…,"value":{"user":…,"value":…}}`) down to the
/// innermost authored value. The old single unwrap left a nested
/// binding object behind, which then failed conversion to `None`.
///
/// Only single-key `{"value": …}` wrappers and binding-shaped objects
/// (a `user`/`script` key present — presence decides, unknown extra
/// keys tolerated, mirroring [`is_binding_object`]) unwrap: a
/// legitimately multi-key object that merely carries a `value`
/// member without any binding key is data, not a wrapper, and must
/// not collapse to that member.
fn unwrap_authored_value(mut v: serde_json::Value) -> serde_json::Value {
    loop {
        let inner = match &v {
            serde_json::Value::Object(obj) => {
                let is_single_key = obj.len() == 1;
                let is_binding_shaped = obj.contains_key("value")
                    && (obj.contains_key("user") || obj.contains_key("script"));
                (is_single_key || is_binding_shaped)
                    .then(|| obj.get("value").cloned())
                    .flatten()
            }
            _ => None,
        };
        match inner {
            Some(inner) => v = inner,
            None => break,
        }
    }
    v
}

/// Round-47 slice-86: failure-path multi-key unwrap, mirroring
/// `authored_convertible`'s conversion-failure branch. A multi-key
/// `{"value": …, "extra": …}` object is legitimate DATA in general
/// (see [`unwrap_authored_value`]) and is left alone by it — but in a
/// position that requires a specific non-object shape (a whole list
/// field, a texture/sound string entry, a combos scalar), a raw
/// object there cannot convert at all, so its `value` member is the
/// authored payload: unwrap it (repeating through
/// `unwrap_authored_value` layers and further multi-key `value`
/// members) instead of yielding empty/placeholder. Non-objects and
/// objects without a `value` member pass through unchanged, so
/// callers only reach for this after their primary parse has failed
/// (non-array/non-string/unconvertible), never as a first resort on
/// data-carrying maps.
fn failure_value_member_unwrap(mut v: serde_json::Value) -> serde_json::Value {
    loop {
        let inner = match &v {
            serde_json::Value::Object(obj) => obj.get("value").cloned(),
            _ => None,
        };
        match inner {
            Some(inner) => v = unwrap_authored_value(inner),
            None => break,
        }
    }
    v
}

/// Whole-field list unwrap: [`unwrap_authored_value`] first (sole-
/// `value`/binding layers); only when that does NOT yield an array
/// (the raw parse would be empty/non-array) does the multi-key
/// failure unwrap above get its turn at the authored list.
///
/// Bare-object single-entry lists: a non-empty object that survives
/// both unwraps is a ONE-entry list authored without the array
/// brackets (`"objects": {"name": …}`, `"effects": {"file": …}`) —
/// wrap it as `[entry]` so every list deserializer built on this
/// helper (`tolerant_list`, `effects_or_empty`, `bind_slots`, the
/// string-slot lists) sees the entry exactly as the array-authored
/// form `[{…}]` would present it, instead of yielding empty and
/// losing the entry (and, for index-addressed lists, shifting every
/// following index). An empty object carries no entry and stays
/// wrong-typed/empty, as do null and other scalars.
fn unwrap_list_field<T>(v: serde_json::Value, data_keys: &[&str]) -> serde_json::Value
where
    T: DeserializeOwned + Default + Serialize,
{
    let v = unwrap_authored_value(v);
    let v = if v.is_array() {
        v
    } else {
        // Gate before the failure-unwrap: it is taken only when the
        // extraction yields a list/entry-shaped (array/object) value
        // AND the authored object passes the sole-flatten gate for
        // entry type `T` (no real `data_keys`, placeholder-or-error
        // parse). A bare-object single entry carrying a scalar/null
        // `value` member beside its real keys keeps the whole object
        // for the wrap below instead of collapsing to that member;
        // a wrapper around a bare string entry likewise stays whole
        // so the entry-level unwrap can recover the string.
        let extracted = failure_value_member_unwrap(v.clone());
        let default_json = serde_json::to_value(T::default()).ok();
        let take = extracted != v
            && matches!(
                extracted,
                serde_json::Value::Array(_) | serde_json::Value::Object(_)
            )
            && sole_wrapper_value_flattens::<T>(&v, &extracted, data_keys, &default_json);
        if take {
            extracted
        } else {
            v
        }
    };
    match v {
        serde_json::Value::Object(obj) if !obj.is_empty() => {
            serde_json::Value::Array(vec![serde_json::Value::Object(obj)])
        }
        other => other,
    }
}

/// Entry-level unwrap for the tolerant list parsers: sole-`value`/
/// binding layers and sole-element arrays repeatedly (the historic
/// entry unwrap), plus the multi-key `{"value": …, "extra": …}`
/// failure-unwrap — taken ONLY when the primary entry parse fails or
/// yields exactly the placeholder default (the wrapper object parsed
/// as a struct entry with every field defaulted is precisely that
/// failure: the real entry sits in its `value` member) and the entry
/// carries none of `data_keys` (the target type's own field names: an
/// entry that arrived with real data keys is data, not a wrapper,
/// however default-valued). `failure_value_member_unwrap` itself
/// repeats through further wrapper layers after each extraction.
fn failure_unwrap_tolerant_entry<T>(
    mut e: serde_json::Value,
    data_keys: &[&str],
) -> serde_json::Value
where
    T: DeserializeOwned + Default + Serialize,
{
    let default_json = serde_json::to_value(T::default()).ok();
    loop {
        e = unwrap_authored_value(e);
        match &e {
            serde_json::Value::Array(inner) if inner.len() == 1 => {
                e = unwrap_authored_value(inner[0].clone());
            }
            serde_json::Value::Object(obj)
                if obj.contains_key("value") && !data_keys.iter().any(|k| obj.contains_key(*k)) =>
            {
                let placeholder_or_err = match serde_json::from_value::<T>(e.clone()) {
                    Ok(parsed) => {
                        default_json.is_some() && serde_json::to_value(&parsed).ok() == default_json
                    }
                    Err(_) => true,
                };
                if placeholder_or_err {
                    let unwrapped = failure_value_member_unwrap(e.clone());
                    if unwrapped != e {
                        e = unwrapped;
                        continue;
                    }
                }
                break;
            }
            _ => break,
        }
    }
    e
}

/// Treats an explicit JSON `null` like a missing field.
/// Plain optional field that Wallpaper Engine may also write as a user-property binding
/// (`{ "user": "...", "value": ... }`, e.g. `parallaxDepth` in 3233141951): takes the binding's
/// `value` (the editor default); `null` -> `None`.
fn unbound<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned + Serialize,
{
    let v = unwrap_authored_value(serde_json::Value::deserialize(deserializer)?);
    if v.is_null() {
        return Ok(None);
    }
    // Finite guard: a clamped out-of-range literal (`1e308`) is a finite
    // f64 but saturates to infinity when converted to an `f32` field
    // (mintime/maxtime are the f32 unbound fields); treat it as missing
    // instead of handing downstream `Some(inf)`. No `f64` unbound field
    // exists, and non-float targets fail the conversion below to `None`
    // either way. A BOOL-typed target is the exception: a huge number
    // is a legitimate non-zero bool (`Some(true)` via the shared
    // `coerce_bool` path below), so route it through coercion instead
    // of dropping it to `None`. Bool-typedness is probed by conversion:
    // the number itself does not convert directly to `T`, but the
    // coerced bool does and serializes back to that same bool (an
    // `f32`/`String` target fails the bool conversion, so the guard
    // above still applies to them).
    if let Some(n) = v.as_f64() {
        if !n.is_finite() || n.abs() > f64::from(f32::MAX) {
            let bool_target = coerce_bool(&v).is_some_and(|b| {
                serde_json::from_value::<T>(v.clone()).is_err()
                    && serde_json::from_value::<T>(serde_json::Value::Bool(b))
                        .ok()
                        .is_some_and(|converted| {
                            serde_json::to_value(&converted)
                                .is_ok_and(|j| j == serde_json::Value::Bool(b))
                        })
            });
            if !bool_target {
                return Ok(None);
            }
        }
    }
    // One mistyped known field must not abort the whole scene parse: treat it as missing.
    // Reuse the `bound_value_or_depth` conversion logic with a `None`
    // fallback (`authored_convertible`): direct conversion first, then
    // tolerant-int (an `f32` mintime/maxtime authored as `"2"` is
    // `Some(2.0)`, not missing) and authored-string coercions
    // (`"1.5"`, bool encodings), then — for a multi-key object that
    // merely carries a `value` member alongside other keys — the
    // failure-unwrap of that member, recursively, instead of dropping
    // the field to `None`.
    Ok(authored_convertible::<T>(&v, 0))
}

/// Model dimensions (`width`/`height`): like [`unbound`] (a user-property binding
/// object contributes its `value`), but i32 dims accept integer floats and numeric
/// strings too (the generic `unbound` i32 path rejected `960.0`/`"960"`), and a
/// non-positive dimension is rejected to the default (`None`) instead of becoming
/// a zero/negative model size downstream.
fn de_model_dim<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = unwrap_authored_value(serde_json::Value::deserialize(deserializer)?);
    if v.is_null() {
        return Ok(None);
    }
    Ok(tolerant_int_value::<i32>(&v).filter(|n| *n > 0))
}

/// `unbound` for plain `i32` fields (object `id`/`parent`, `colorBlendMode`): like
/// [`de_model_dim`] but without the positivity filter — integer-valued floats
/// (`12.0`) and numeric strings (`"12"`) are accepted instead of collapsing to
/// `None`, and a user-property binding object contributes its `value`.
fn de_unbound_i32<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = unwrap_authored_value(serde_json::Value::deserialize(deserializer)?);
    if v.is_null() {
        return Ok(None);
    }
    Ok(tolerant_int_value::<i32>(&v))
}

/// Whole-section tolerance: explicit `null` AND wrong-typed sections (a string where
/// the `camera` object belongs, an object where `objects` belongs, …) take `T::default()`
/// instead of aborting the whole scene parse. Fields inside a well-typed section use
/// their own per-field helpers below (present-null orthogonal dimensions, camera
/// strings, bound values) so one bad scalar does not discard the whole section.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + serde::de::DeserializeOwned + Serialize,
{
    let v = serde_json::Value::deserialize(deserializer)?;
    if v.is_null() {
        return Ok(T::default());
    }
    // Sole-array fallback: a section authored as `[{…}]` (repeatedly,
    // combined with sole-`value` layers) converts from its sole inner
    // value when the original does not convert to `T` at all. A genuine
    // array-typed `T` never reaches this (the original parses first).
    let try_sole_array = |val: &serde_json::Value| -> Option<T> {
        let (candidate, _) = sole_root_unwrapped::<T>(val.clone());
        if candidate == *val {
            None
        } else {
            serde_json::from_value(candidate).ok()
        }
    };
    let unwrapped = unwrap_authored_value(v.clone());
    if unwrapped == v {
        // Multi-key section wrapper (`{"value": {…}, "extra": …}`): the
        // sole/binding unwrap leaves it untouched and parsing it as `T`
        // would silently yield the default section — failure-unwrap to
        // the `value` member (masked like the sole-`value` branch below:
        // an original parse re-serializing with a `value` key is data).
        let failure_candidate = sole_root_unwrapped::<T>(failure_value_member_unwrap(v.clone())).0;
        if failure_candidate != v {
            if let Ok(orig) = serde_json::from_value::<T>(v.clone()) {
                // Gate (same as `failure_unwrap_tolerant_entry`): only a
                // placeholder/default primary parse (serialized exactly
                // to `T::default()`) lets the failure-unwrap win — a
                // primary parse with real non-default section data is
                // kept (the wrapper's other keys are section fields).
                let default_json = serde_json::to_value(T::default()).ok();
                let placeholder = match serde_json::to_value(&orig) {
                    Ok(j) => {
                        if matches!(j, serde_json::Value::Object(ref obj) if obj.contains_key("value"))
                        {
                            return Ok(orig);
                        }
                        default_json.is_some() && Some(j) == default_json
                    }
                    Err(_) => false,
                };
                if !placeholder {
                    return Ok(orig);
                }
                if let Ok(converted) = serde_json::from_value::<T>(failure_candidate.clone()) {
                    return Ok(converted);
                }
                return Ok(orig);
            }
            if let Ok(converted) = serde_json::from_value::<T>(failure_candidate) {
                return Ok(converted);
            }
            return Ok(T::default());
        }
        let converted = serde_json::from_value(v.clone())
            .ok()
            .or_else(|| try_sole_array(&v));
        return Ok(converted.unwrap_or_default());
    }
    // The value carries a `value` wrapper/binding layer. Unwrapping it
    // unconditionally collapses a legitimately sole-`"value"`-key MAP
    // (a shader constant literally named `value`) to its inner value,
    // losing the entry — so try the ORIGINAL value first: when `T`
    // consumes the top-level `value` key (a map entry, or a struct
    // field actually named `value`), the serialized result still
    // carries a `value` key and the original is data, not a wrapper.
    // A struct section that merely ignores the unknown wrapper keys
    // (no `value` in its serialization) falls through to the unwrapped
    // parse, preserving the binding unwrap for scalar/section fields.
    //
    // Exception (sole-value masking): when EVERY raw key is a binding
    // meta key (`user`/`script`/`value`/`scriptproperties`) and the
    // unwrapped inner value is an object that itself parses as `T`,
    // the value is a binding/sole wrapper around a `T` — the
    // serialized-original `value` check below would mask the unwrap
    // (a Map `T` trivially re-serializes its `value` entry) and keep
    // the meta wrapper as data. Prefer the unwrapped parse there. A
    // sole-`"value"` data map with a non-object inner value (the
    // shader-constant case) never reaches this: its unwrapped form
    // is not an object.
    //
    // Gated for map targets: the exception additionally requires a
    // binding key (`user`/`script`, the binding-shaped pair
    // `unwrap_authored_value` itself keys on). A sole-`{"value": {…}}`
    // object with NO binding key is data for a map target (a shader
    // constant literally named `value` whose value is an object):
    // the exception used to collapse it to the inner object and lose
    // the entry. Without a binding key the serialized-original check
    // below keeps such a map verbatim, while a struct section still
    // falls through to the unwrapped parse there (its original parse
    // re-serializes without a `value` key).
    let all_meta_keys = matches!(&v, serde_json::Value::Object(obj)
        if obj.contains_key("value")
            && (obj.contains_key("user") || obj.contains_key("script"))
            && obj.keys().all(|k| matches!(k.as_str(), "user" | "script" | "value" | "scriptproperties")));
    if all_meta_keys && unwrapped.is_object() {
        if let Ok(converted) = serde_json::from_value::<T>(unwrapped.clone()) {
            return Ok(converted);
        }
    }
    if let Ok(orig) = serde_json::from_value::<T>(v.clone()) {
        if let Ok(j) = serde_json::to_value(&orig) {
            if matches!(j, serde_json::Value::Object(ref obj) if obj.contains_key("value")) {
                return Ok(orig);
            }
        }
    }
    let converted = serde_json::from_value(unwrapped.clone())
        .ok()
        .or_else(|| try_sole_array(&unwrapped))
        .or_else(|| try_sole_array(&v));
    Ok(converted.unwrap_or_default())
}

/// Camera vector strings: null or wrong-typed values take the field default instead of
/// aborting the whole scene parse.
macro_rules! string_default_field {
    ($name:ident, $def:expr) => {
        fn $name<'de, D>(deserializer: D) -> Result<String, D::Error>
        where
            D: Deserializer<'de>,
        {
            // `authored_convertible` (not just `unwrap_authored_value`):
            // a multi-key binding/wrapper carrying a `value` member
            // alongside other keys contributes that member instead of
            // collapsing the field to its default.
            let v = serde_json::Value::deserialize(deserializer)?;
            Ok(authored_convertible::<String>(&v, 0).unwrap_or_else(|| $def.to_string()))
        }
    };
}
string_default_field!(de_camera_center, "0 0 0");
string_default_field!(de_camera_eye, "0 0 1");
string_default_field!(de_camera_up, "0 1 0");
string_default_field!(de_empty_string, "");
string_default_field!(de_blending_str, "normal");
string_default_field!(de_disabled_str, "disabled");
string_default_field!(de_nocull_str, "nocull");

/// Numeric camera/projection fields: present-null or wrong-typed values take the
/// field default instead of aborting the section.
macro_rules! f32_default_field {
    ($name:ident, $def:expr) => {
        fn $name<'de, D>(deserializer: D) -> Result<f32, D::Error>
        where
            D: Deserializer<'de>,
        {
            // `authored_convertible`: direct conversion (with the
            // non-finite poison guard), numeric strings (`"2560"` ortho
            // width/height) through the authored string coercion, and
            // multi-key binding/wrapper `value` members — instead of
            // only the single-key/binding-shaped unwrap.
            let v = serde_json::Value::deserialize(deserializer)?;
            Ok(authored_convertible::<f32>(&v, 0).unwrap_or($def))
        }
    };
}
f32_default_field!(de_ortho_width, 1920.0);
f32_default_field!(de_ortho_height, 1080.0);

fn de_ortho_auto<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    // `authored_convertible` (via its string-scalar fallback): `1`,
    // `"true"`, and `"1.0"` count as true, exactly like the bound bool
    // paths; multi-key binding/wrapper `value` members contribute too.
    let v = serde_json::Value::deserialize(deserializer)?;
    Ok(authored_convertible::<bool>(&v, 0).unwrap_or(false))
}

/// Sole-flatten gate shared by the list flatten sites
/// (`tolerant_list`/`effects_or_empty`/`bind_slots` sole-nested-array
/// flatten and `unwrap_list_field`'s whole-field wrapper): a
/// multi-key `{"value": …, …}` sole element/wrapper flattens to its
/// `value` member ONLY when that extraction is the sole reason the
/// candidate differs (`extracted != authored`), the authored form
/// carries none of the entry type's own `data_keys` (an entry that
/// arrived with real data keys is data, however default-valued —
/// mirror of `failure_unwrap_tolerant_entry`), and the authored form
/// parses as `T` to exactly the placeholder default (or fails to
/// parse at all). A plain nested array (no extraction) flattens
/// unconditionally. `default_json` is `T::default()` serialized.
fn sole_wrapper_value_flattens<T>(
    authored: &serde_json::Value,
    extracted: &serde_json::Value,
    data_keys: &[&str],
    default_json: &Option<serde_json::Value>,
) -> bool
where
    T: DeserializeOwned + Serialize,
{
    if extracted == authored {
        return true;
    }
    if let serde_json::Value::Object(obj) = authored {
        if data_keys.iter().any(|k| obj.contains_key(*k)) {
            return false;
        }
    }
    match serde_json::from_value::<T>(authored.clone()) {
        Ok(parsed) => default_json.is_some() && serde_json::to_value(&parsed).ok() == *default_json,
        Err(_) => true,
    }
}

/// Object `effects`: null/wrong-typed → empty; malformed entries become a
/// placeholder default entry instead of aborting the scene (like a missing effect
/// file) — dropping them would shift the indices of the effects that follow.
fn effects_or_empty<'de, D>(deserializer: D) -> Result<Vec<SceneEffectRef>, D::Error>
where
    D: Deserializer<'de>,
{
    // Round-47 slice-86: a multi-key whole-field wrapper
    // (`{"value":[…],"extra":…}`) failure-unwraps to its list when
    // the raw value is not an array (gated by `unwrap_list_field`).
    let v = unwrap_list_field::<SceneEffectRef>(
        serde_json::Value::deserialize(deserializer)?,
        &["file", "name", "visible", "passes"],
    );
    Ok(match v {
        serde_json::Value::Array(arr) => {
            // Field-level sole nested array flatten (`[[…]]` → inner
            // list, repeatedly, like `tolerant_list`): without it the
            // inner array became one placeholder entry and every real
            // effect was lost.
            let mut arr = arr;
            let default_json = serde_json::to_value(SceneEffectRef::default()).ok();
            loop {
                if arr.len() == 1 {
                    // Round-47 slice-86: a sole multi-key wrapper
                    // holding the array (`[{"value":[…],"extra":…}]`)
                    // flattens too (failure-unwrap, only taken when
                    // the candidate actually is an array) — placeholder-
                    // gated like `tolerant_list` (round-56): a sole
                    // element that itself parses as a real, non-default
                    // `SceneEffectRef` (or carries its data keys) beside
                    // its `value` member is DATA (one entry), not a
                    // wrapper around the list, so the flatten must not
                    // discard it.
                    let authored = unwrap_authored_value(arr[0].clone());
                    let inner = failure_value_member_unwrap(authored.clone());
                    let flattens = matches!(inner, serde_json::Value::Array(_))
                        && sole_wrapper_value_flattens::<SceneEffectRef>(
                            &authored,
                            &inner,
                            &["file", "name", "visible", "passes"],
                            &default_json,
                        );
                    if flattens {
                        if let serde_json::Value::Array(inner_arr) = inner {
                            arr = inner_arr;
                            continue;
                        }
                    }
                }
                break;
            }
            arr.iter()
                .map(|e| {
                    // Sole-element array entries unwrap like the renderer's raw
                    // parser (binding-shaped cameras/objects), instead of
                    // deserializing to a default placeholder; a multi-key
                    // `{"value": …, "extra": …}` entry whose primary parse
                    // yields only the placeholder failure-unwraps too
                    // (unless it carries real SceneEffectRef data keys).
                    let e = failure_unwrap_tolerant_entry::<SceneEffectRef>(
                        e.clone(),
                        &["file", "name", "visible", "passes"],
                    );
                    serde_json::from_value(e).unwrap_or_default()
                })
                .collect()
        }
        _ => Vec::new(),
    })
}

/// Per-entry tolerant struct list: null/wrong-typed → empty; each array entry is
/// parsed independently and malformed/non-object entries become a placeholder
/// `T::default()` entry, so one bad entry cannot discard the whole list NOR shift
/// the indices of the entries after it (objects, animation layers, passes…).
fn tolerant_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default + Serialize,
{
    // Round-47 slice-86: multi-key whole-field wrapper failure-unwrap
    // (gated by `unwrap_list_field`).
    let v = unwrap_list_field::<T>(serde_json::Value::deserialize(deserializer)?, &[]);
    Ok(match v {
        serde_json::Value::Array(arr) => {
            // Field-level sole nested array flatten (`[[…]]` → inner
            // list, repeatedly): without it the inner array became one
            // placeholder entry and every real entry was lost.
            let mut arr = arr;
            // Placeholder probe for the sole-flatten gate below (same
            // `T::default()` serialization `failure_unwrap_tolerant_entry`
            // compares against).
            let default_json = serde_json::to_value(T::default()).ok();
            loop {
                if arr.len() == 1 {
                    // Round-47 slice-86: a sole multi-key wrapper
                    // holding the array (`[{"value":[…],"extra":…}]`)
                    // flattens too (failure-unwrap, only taken when
                    // the candidate actually is an array) — placeholder-
                    // gated (round-55, via `sole_wrapper_value_flattens`):
                    // a sole element that itself parses as a real,
                    // non-default `T` entry beside its `value` member
                    // is DATA (one entry), not a wrapper around the
                    // list, so the flatten must not discard it (the
                    // per-entry unwrap below applies the same gate). A
                    // plain nested array (`[[…]]`, no `value`
                    // extraction) flattens unconditionally, and a sole
                    // element whose entry parse fails or yields exactly
                    // the placeholder default flattens too.
                    let authored = unwrap_authored_value(arr[0].clone());
                    let inner = failure_value_member_unwrap(authored.clone());
                    let flattens = matches!(inner, serde_json::Value::Array(_))
                        && sole_wrapper_value_flattens::<T>(&authored, &inner, &[], &default_json);
                    if flattens {
                        if let serde_json::Value::Array(inner_arr) = inner {
                            arr = inner_arr;
                            continue;
                        }
                    }
                }
                break;
            }
            arr.iter()
                .map(|e| {
                    // Complete entry unwrap (like `effects_or_empty`):
                    // sole-`value` layers and sole-element arrays,
                    // repeatedly, down to the entry object; a multi-key
                    // `{"value": …, "extra": …}` entry whose primary
                    // parse fails or yields only the placeholder default
                    // failure-unwraps to its `value` member instead.
                    let e = failure_unwrap_tolerant_entry::<T>(e.clone(), &[]);
                    serde_json::from_value(e).unwrap_or_default()
                })
                .collect()
        }
        _ => Vec::new(),
    })
}

/// Effect-pass binds: like [`tolerant_list`], but entries whose texture slot
/// `index` is out of range are skipped — only `g_Texture0`..`g_Texture7` exist
/// (mirrors the renderer's mirrored parser, which restricts bind indices to
/// 0–7), so an index ≥ 8 would otherwise alias/wrap downstream.
fn bind_slots<'de, D>(deserializer: D) -> Result<Vec<EffectBindSlot>, D::Error>
where
    D: Deserializer<'de>,
{
    // Round-47 slice-86: multi-key whole-field wrapper failure-unwrap
    // (gated by `unwrap_list_field`).
    let v = unwrap_list_field::<EffectBindSlot>(
        serde_json::Value::deserialize(deserializer)?,
        &["index", "name"],
    );
    Ok(match v {
        serde_json::Value::Array(arr) => {
            // Field-level sole nested array flatten (`[[…]]` → inner
            // list, repeatedly, like `tolerant_list`/`effects_or_empty`).
            let mut arr = arr;
            let default_json = serde_json::to_value(EffectBindSlot::default()).ok();
            loop {
                if arr.len() == 1 {
                    // Round-47 slice-86: a sole multi-key wrapper
                    // holding the array (`[{"value":[…],"extra":…}]`)
                    // flattens too (failure-unwrap, only taken when
                    // the candidate actually is an array) — placeholder-
                    // gated like `tolerant_list` (round-56): a sole
                    // element that itself parses as a real, non-default
                    // `EffectBindSlot` (or carries `index`/`name`)
                    // beside its `value` member is DATA (one entry),
                    // not a wrapper around the list.
                    let authored = unwrap_authored_value(arr[0].clone());
                    let inner = failure_value_member_unwrap(authored.clone());
                    let flattens = matches!(inner, serde_json::Value::Array(_))
                        && sole_wrapper_value_flattens::<EffectBindSlot>(
                            &authored,
                            &inner,
                            &["index", "name"],
                            &default_json,
                        );
                    if flattens {
                        if let serde_json::Value::Array(inner_arr) = inner {
                            arr = inner_arr;
                            continue;
                        }
                    }
                }
                break;
            }
            arr.iter()
                .filter_map(|e| {
                    // Entry unwrap BEFORE the index guard below:
                    // sole-`value` layers and sole-element arrays
                    // repeatedly (like `tolerant_list` entries), plus the
                    // multi-key `{"value": …, "extra": …}` failure-unwrap
                    // (taken when the wrapper object parses only to the
                    // placeholder default and carries no real
                    // `index`/`name` data keys), so a wrapped bind
                    // entry's raw `index` is judged on the real entry
                    // object — never defaulted to slot 0 by the wrapper.
                    let e = failure_unwrap_tolerant_entry::<EffectBindSlot>(
                        e.clone(),
                        &["index", "name"],
                    );
                    // Judge the RAW index first: the struct's tolerant field would
                    // default an out-of-range index (e.g. 1e30) to 0, which reads as
                    // a valid first slot. A present-but-unusable or ≥ 8 index skips
                    // the whole bind entry; a missing index keeps the tolerant 0.
                    if let Some(raw_index) = e.get("index") {
                        match tolerant_int_value::<usize>(raw_index) {
                            Some(i) if i < 8 => {}
                            _ => return None,
                        }
                    }
                    serde_json::from_value::<EffectBindSlot>(e).ok()
                })
                .filter(|b| b.index < 8)
                .collect()
        }
        _ => Vec::new(),
    })
}

/// `Option<HashMap<String, Value>>` (instanceoverride): null or wrong-typed → `None`
/// instead of aborting the containing object. The whole map is NOT
/// authored-value unwrapped: a sole-`"value"`-key map is data (an
/// override entry literally named `value`), and unwrapping would
/// collapse it to the inner value and lose the entry.
fn opt_value_map<'de, D>(
    deserializer: D,
) -> Result<Option<HashMap<String, serde_json::Value>>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(deserializer)?;
    // Sole-array fallback (`[{...}]` around the map): the primary parse
    // above already failed (a map target never parses an array), and a
    // sole-`"value"`-key map stays data because only arrays unwrap here.
    Ok(serde_json::from_value(v.clone())
        .ok()
        .or_else(|| serde_json::from_value(sole_array_unwrap(v)).ok()))
}

/// Integer-from-finite-float conversion with an explicit range check: an
/// integral float outside the target type's range is REJECTED (the caller then
/// takes its default) instead of saturating-cast (`1e30 as i32` would silently
/// become `i32::MAX`, `-1.0 as usize` would become `usize::MAX`).
trait FloatIntegralInt: Sized {
    fn from_integral_f64(f: f64) -> Option<Self>;
}
/// Bounds are exact powers-of-two edges: `max_exclusive` is one past the type's
/// maximum, exactly representable in `f64` for every instantiated type.
macro_rules! impl_float_integral_int {
    ($t:ty, $min:expr, $max_exclusive:expr) => {
        impl FloatIntegralInt for $t {
            fn from_integral_f64(f: f64) -> Option<Self> {
                (f.is_finite() && f.fract() == 0.0 && f >= $min && f < $max_exclusive)
                    .then(|| f as $t)
            }
        }
    };
}
impl_float_integral_int!(i32, -2147483648.0, 2147483648.0);
impl_float_integral_int!(i64, -9223372036854775808.0, 9223372036854775808.0);
impl_float_integral_int!(u32, 0.0, 4294967296.0);
impl_float_integral_int!(usize, 0.0, usize::MAX as f64);

/// Tolerant integer from a JSON value: exact typed integers, integer-valued
/// floats within range, and numeric strings (trimmed; plain integers, then
/// integer-valued floats like `"12.0"`). Anything else is `None`.
fn tolerant_int_value<T>(v: &serde_json::Value) -> Option<T>
where
    T: serde::de::DeserializeOwned + FloatIntegralInt + std::str::FromStr,
{
    // Route through authored-value unwrapping (mirroring `unbound`):
    // a binding/wrapper object (`{"user":…,"value":12}`,
    // `{"value":{"value":12}}`) contributes its innermost `value`
    // instead of failing conversion to the field default. This
    // covers every tolerant-int caller (macro fields, scale, combos,
    // bind indices), including ones that already unwrapped.
    // Sole-element arrays unwrap in the same loop (`[12]`, `[[12]]`,
    // `[{"value": 12}]`, `{"value": [12]}` in either composition
    // order): an array never converts to an integer target, so the
    // sole element is the authored scalar every other path accepts;
    // a multi-element array still fails closed to the default.
    let mut v = v;
    loop {
        if let Some(inner) = v.as_object().and_then(|o| o.get("value")) {
            v = inner;
            continue;
        }
        match v.as_array() {
            Some(arr) if arr.len() == 1 => v = &arr[0],
            _ => break,
        }
    }
    serde_json::from_value::<T>(v.clone())
        .ok()
        .or_else(|| v.as_f64().and_then(T::from_integral_f64))
        .or_else(|| {
            v.as_str().and_then(|s| {
                let t = s.trim();
                t.parse::<T>()
                    .ok()
                    .or_else(|| t.parse::<f64>().ok().and_then(T::from_integral_f64))
            })
        })
}

/// Integer-float fallback for bare `from_value::<T>` conversions:
/// serde_json refuses `2.0` for an `i32` target, so an authored
/// integer-valued float (or numeric string) that `tolerant_int_value`
/// accepts converts through its integer form instead of collapsing to
/// the field fallback. Targets that cannot take the integer (strings,
/// bools, …) simply fail the retry and keep the old behavior.
fn int_float_fallback<T>(value: &serde_json::Value) -> Option<T>
where
    T: DeserializeOwned + Serialize,
{
    let iv = tolerant_int_value::<i64>(value)?;
    let converted = serde_json::from_value::<T>(serde_json::Value::Number(iv.into())).ok()?;
    if is_nonfinite_poison(&converted, value) {
        None
    } else {
        Some(converted)
    }
}

/// Tolerant scalar fields: present-null or wrong-typed values take the documented
/// default (0 / false / scale 1) instead of aborting the containing entry.
/// Integer-valued floats (range-checked) and numeric strings are accepted.
macro_rules! tolerant_int_field {
    ($name:ident, $t:ty, $def:expr) => {
        fn $name<'de, D>(deserializer: D) -> Result<$t, D::Error>
        where
            D: Deserializer<'de>,
        {
            let v = serde_json::Value::deserialize(deserializer)?;
            Ok(tolerant_int_value::<$t>(&v).unwrap_or($def))
        }
    };
}
tolerant_int_field!(de_i32_zero, i32, 0);
tolerant_int_field!(de_usize_zero, usize, 0);

/// FBO scale: tolerant u32, clamped to a minimum of 1 — a zero or negative
/// scale would size the framebuffer to nothing (0) or wrap, so both take the
/// documented minimum (explicit `0` parses as 0 and is clamped, not defaulted
/// through the missing-field path).
fn de_scale_u32<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(deserializer)?;
    // Capped at 64 like the renderer's mirrored FBO parser (`MAX_FBO_SCALE`): an
    // unbounded u32 scale would size the framebuffer astronomically.
    Ok(tolerant_int_value::<u32>(&v).unwrap_or(1).clamp(1, 64))
}

fn de_bool_false<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    // `authored_convertible` (via its string-scalar fallback): `1`,
    // `"true"`, and `"1.0"` count as true, exactly like the bound bool
    // paths; multi-key binding/wrapper `value` members contribute too.
    let v = serde_json::Value::deserialize(deserializer)?;
    Ok(authored_convertible::<bool>(&v, 0).unwrap_or(false))
}

/// Texture slots (`Vec<Option<String>>`): per-entry placeholder `None` keeps
/// slot indices aligned (a numeric/null entry must not shift later textures
/// into the wrong slots, nor drop the whole list).
fn texture_slots<'de, D>(deserializer: D) -> Result<Vec<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    // Round-47 slice-86: multi-key whole-field wrapper failure-unwrap
    // (gated by `unwrap_list_field`).
    let v = unwrap_list_field::<Option<String>>(serde_json::Value::deserialize(deserializer)?, &[]);
    Ok(match v {
        serde_json::Value::Array(arr) => {
            // Field-level sole nested array flatten (`[[…]]` → inner
            // list, repeatedly, like `tolerant_list`): without it the
            // inner array became one `None` slot and every real texture
            // was lost.
            let mut arr = arr;
            loop {
                if arr.len() == 1 {
                    // Round-47 slice-86: a sole multi-key wrapper
                    // holding the array (`[{"value":[…],"extra":…}]`)
                    // flattens too (failure-unwrap, only taken when
                    // the candidate actually is an array).
                    let inner = failure_value_member_unwrap(unwrap_authored_value(arr[0].clone()));
                    if let serde_json::Value::Array(inner_arr) = inner {
                        arr = inner_arr;
                        continue;
                    }
                }
                break;
            }
            arr.iter()
                .map(|e| {
                    // Entry unwrap: sole-`value` layers and sole-element
                    // arrays repeatedly (like `tolerant_list` entries),
                    // so a wrapped slot's string is judged on the real
                    // entry value. Round-47 slice-86: a multi-key
                    // entry object is not a string at all, so its
                    // `value` member failure-unwraps before `as_str`
                    // (a non-string member still yields the `None`
                    // placeholder, preserving slot indices).
                    let mut e = unwrap_authored_value(e.clone());
                    loop {
                        match &e {
                            serde_json::Value::Array(inner) if inner.len() == 1 => {
                                e = unwrap_authored_value(inner[0].clone());
                            }
                            serde_json::Value::Object(obj) => match obj.get("value") {
                                Some(inner) => {
                                    e = unwrap_authored_value(inner.clone());
                                }
                                None => break,
                            },
                            _ => break,
                        }
                    }
                    e.as_str().map(String::from)
                })
                .collect()
        }
        _ => Vec::new(),
    })
}

/// `combos` map: entries are parsed individually (integer-valued floats and
/// numeric strings accepted); one bad entry drops only itself.
fn combos_map<'de, D>(deserializer: D) -> Result<HashMap<String, i32>, D::Error>
where
    D: Deserializer<'de>,
{
    // The whole combos map is NOT unwrapped first (a sole-`"value"`
    // combo is data, not a binding wrapper — unwrapping collapsed it
    // away); only the scalar entry values unwrap below. But when the
    // raw map parses EMPTY, fall back to the unwrapped map: a wrapped
    // combos map (`{"value": {...}}` / binding-shaped) parses to
    // nothing as a raw map (its `value`/`user` entries are not ints)
    // while its unwrapped inner object is the real combos map. A
    // sole-`"value"` data combo with an integer value parses
    // non-empty above and never reaches the fallback.
    let v = serde_json::Value::deserialize(deserializer)?;
    let parse_obj = |obj: serde_json::Map<String, serde_json::Value>| -> HashMap<String, i32> {
        obj.into_iter()
            .filter_map(|(k, val)| {
                // Authored binding/wrapper objects contribute their
                // innermost `value` (like `unbound`). Round-47
                // slice-86: a multi-key wrapper object cannot convert
                // to an int/bool at all, so its `value` member
                // failure-unwraps first — its boolean then maps 0/1
                // below like a bare boolean combo (a plain scalar
                // entry, including a sole-`"value"` data combo's int,
                // is untouched: it is not an object).
                let val = failure_value_member_unwrap(unwrap_authored_value(val));
                // Booleans map 0/1 (mirroring the renderer's combo parser):
                // dropping them lost the combo entirely and let the
                // material's own combos win the merge.
                let n = match &val {
                    serde_json::Value::Bool(b) => Some(i32::from(*b)),
                    _ => tolerant_int_value::<i32>(&val),
                };
                n.map(|n| (k, n))
            })
            .collect()
    };
    let mut parsed = match &v {
        serde_json::Value::Object(obj) => parse_obj(obj.clone()),
        _ => HashMap::new(),
    };
    if parsed.is_empty() {
        // Round-47 slice-86: the empty-gated fallback also reaches a
        // multi-key whole-map wrapper (`{"value":{…},"extra":…}`),
        // whose entries are not ints as a raw map — a sole-`"value"`
        // data combo with an int value parsed non-empty above and
        // never reaches this, exactly as before.
        // Sole-array layers unwrap between the authored/failure steps
        // (`[{…}]`, `{"value":[{…}],"extra":…}`, `[{"value":{…},…}]`):
        // each Object candidate is tried as the raw map FIRST (so a
        // sole-`"value"` data combo inside the array keeps its int),
        // and only an empty try failure-unwraps further.
        let mut candidate = failure_value_member_unwrap(unwrap_authored_value(v));
        loop {
            match candidate {
                serde_json::Value::Array(arr) if arr.len() == 1 => {
                    candidate = arr.into_iter().next().unwrap_or(serde_json::Value::Null);
                }
                serde_json::Value::Object(obj) => {
                    let before = serde_json::Value::Object(obj.clone());
                    let attempt = parse_obj(obj.clone());
                    if !attempt.is_empty() {
                        parsed = attempt;
                        break;
                    }
                    let next = failure_value_member_unwrap(unwrap_authored_value(
                        serde_json::Value::Object(obj),
                    ));
                    if next == before {
                        break;
                    }
                    candidate = next;
                }
                _ => break,
            }
        }
    }
    Ok(parsed)
}

/// Sound path list: null/wrong-typed → `None`; a non-string entry is skipped
/// individually instead of discarding the whole list.
fn de_sound_list<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    // Round-47 slice-86: multi-key whole-field wrapper failure-unwrap
    // (gated by `unwrap_list_field`).
    let v = unwrap_list_field::<String>(serde_json::Value::deserialize(deserializer)?, &[]);
    Ok(match v {
        serde_json::Value::Array(arr) => {
            // Field-level sole nested array flatten (`[[…]]` → inner
            // list, repeatedly, like `tolerant_list`): without it the
            // inner array became one dropped entry and every real
            // sound was lost.
            let mut arr = arr;
            loop {
                if arr.len() == 1 {
                    // Round-47 slice-86: a sole multi-key wrapper
                    // holding the array (`[{"value":[…],"extra":…}]`)
                    // flattens too (failure-unwrap, only taken when
                    // the candidate actually is an array).
                    let inner = failure_value_member_unwrap(unwrap_authored_value(arr[0].clone()));
                    if let serde_json::Value::Array(inner_arr) = inner {
                        arr = inner_arr;
                        continue;
                    }
                }
                break;
            }
            Some(
                arr.iter()
                    .filter_map(|e| {
                        // Entry unwrap: sole-`value` layers and
                        // sole-element arrays repeatedly (like
                        // `tolerant_list` entries), so a wrapped entry's
                        // string is judged on the real entry value.
                        // Round-47 slice-86: a multi-key entry object
                        // is not a string, so its `value` member
                        // failure-unwraps before `as_str` (a non-string
                        // member stays dropped, as before).
                        let mut e = unwrap_authored_value(e.clone());
                        loop {
                            match &e {
                                serde_json::Value::Array(inner) if inner.len() == 1 => {
                                    e = unwrap_authored_value(inner[0].clone());
                                }
                                serde_json::Value::Object(obj) => match obj.get("value") {
                                    Some(inner) => {
                                        e = unwrap_authored_value(inner.clone());
                                    }
                                    None => break,
                                },
                                _ => break,
                            }
                        }
                        e.as_str().map(String::from)
                    })
                    .collect(),
            )
        }
        _ => None,
    })
}

/// Raw authored `playbackmode` exactly as written in the scene
/// (bound forms included): the typed `playbackmode` field resolves
/// through [`unbound`], which strips a user/script binding (and any
/// condition) down to its authored default string — planning that
/// resolves live bound modes needs the raw form preserved here.
fn de_playbackmode_raw<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(deserializer)?;
    Ok(if v.is_null() { None } else { Some(v) })
}

/// Typed `playbackmode` derived from the raw authored form captured
/// by `de_playbackmode_raw`: exactly `unbound`'s resolution for a
/// `String` target (binding/wrapper layers unwrap to the authored
/// default string; null and non-strings become `None`).
/// `authored_convertible` (rather than `unwrap_authored_value` plus
/// the scalar fallbacks) also unwraps a MULTI-key binding/wrapper's
/// `value` member on conversion failure, so such a raw form resolves
/// to its authored default instead of `None`.
fn playbackmode_typed_from_raw(raw: &Option<serde_json::Value>) -> Option<String> {
    let v = raw.as_ref()?;
    if v.is_null() {
        return None;
    }
    authored_convertible::<String>(v, 0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneFile {
    #[serde(default, deserialize_with = "null_as_default")]
    pub camera: SceneCamera,
    #[serde(default, deserialize_with = "null_as_default")]
    pub general: SceneGeneral,
    #[serde(default, deserialize_with = "tolerant_list")]
    pub objects: Vec<SceneObject>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneCamera {
    #[serde(default = "default_zero_vec3", deserialize_with = "de_camera_center")]
    pub center: String,
    #[serde(default = "default_eye_vec3", deserialize_with = "de_camera_eye")]
    pub eye: String,
    #[serde(default = "default_up_vec3", deserialize_with = "de_camera_up")]
    pub up: String,
}
fn default_zero_vec3() -> String {
    "0 0 0".into()
}
fn default_eye_vec3() -> String {
    "0 0 1".into()
}
fn default_up_vec3() -> String {
    "0 1 0".into()
}
impl Default for SceneCamera {
    fn default() -> Self {
        Self {
            center: default_zero_vec3(),
            eye: default_eye_vec3(),
            up: default_up_vec3(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrthogonalProjection {
    #[serde(default = "default_width", deserialize_with = "de_ortho_width")]
    pub width: f32,
    #[serde(default = "default_height", deserialize_with = "de_ortho_height")]
    pub height: f32,
    #[serde(default, deserialize_with = "de_ortho_auto")]
    pub auto: bool,
}
fn default_width() -> f32 {
    1920.0
}
fn default_height() -> f32 {
    1080.0
}
impl Default for OrthogonalProjection {
    fn default() -> Self {
        Self {
            width: 1920.0,
            height: 1080.0,
            auto: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneGeneral {
    #[serde(default, deserialize_with = "null_as_default")]
    pub orthogonalprojection: OrthogonalProjection,
    #[serde(
        default = "default_clear_color",
        deserialize_with = "de_bound_zero_vec"
    )]
    pub clearcolor: UserBoundValue<String>,
    #[serde(default, deserialize_with = "unbound")]
    pub clearenabled: Option<bool>,
    #[serde(default, deserialize_with = "bound_option")]
    pub cameraparallax: Option<UserBoundValue<bool>>,
    #[serde(default, deserialize_with = "bound_option")]
    pub cameraparallaxamount: Option<UserBoundValue<f32>>,
    #[serde(default, deserialize_with = "bound_option")]
    pub cameraparallaxdelay: Option<UserBoundValue<f32>>,
    #[serde(default, deserialize_with = "bound_option")]
    pub cameraparallaxmouseinfluence: Option<UserBoundValue<f32>>,
    #[serde(default, deserialize_with = "bound_option")]
    pub bloom: Option<UserBoundValue<bool>>,
    #[serde(default, deserialize_with = "bound_option")]
    pub bloomstrength: Option<UserBoundValue<f32>>,
    #[serde(default, deserialize_with = "bound_option")]
    pub bloomthreshold: Option<UserBoundValue<f32>>,
    #[serde(default, deserialize_with = "unbound")]
    pub ambientcolor: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    pub skylightcolor: Option<String>,
}
fn default_clear_color() -> UserBoundValue<String> {
    UserBoundValue::Plain("0 0 0".into())
}

impl Default for SceneGeneral {
    fn default() -> Self {
        Self {
            orthogonalprojection: OrthogonalProjection::default(),
            clearcolor: default_clear_color(),
            clearenabled: None,
            cameraparallax: None,
            cameraparallaxamount: None,
            cameraparallaxdelay: None,
            cameraparallaxmouseinfluence: None,
            bloom: None,
            bloomstrength: None,
            bloomthreshold: None,
            ambientcolor: None,
            skylightcolor: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SceneObject {
    #[serde(default, deserialize_with = "de_unbound_i32")]
    pub id: Option<i32>,
    #[serde(default, deserialize_with = "de_unbound_i32")]
    pub parent: Option<i32>,
    // Present-null/non-string name takes the empty default instead of aborting the scene.
    #[serde(default, deserialize_with = "de_empty_string")]
    pub name: String,
    #[serde(default = "default_visible", deserialize_with = "de_bound_visible")]
    pub visible: UserBoundValue<bool>,
    #[serde(default = "default_origin", deserialize_with = "de_bound_zero_vec")]
    pub origin: UserBoundValue<String>,
    #[serde(default = "default_scale", deserialize_with = "de_bound_one_vec")]
    pub scale: UserBoundValue<String>,
    #[serde(default = "default_angles", deserialize_with = "de_bound_zero_vec")]
    pub angles: UserBoundValue<String>,
    #[serde(default, deserialize_with = "bound_option")]
    pub size: Option<UserBoundValue<String>>,
    #[serde(default, deserialize_with = "unbound")]
    pub alignment: Option<String>,
    /// Composition layers: start from the scene behind the layer (`true`, the default) or
    /// from transparent (only the child layers are captured).
    #[serde(default, deserialize_with = "unbound")]
    pub copybackground: Option<bool>,
    #[serde(default = "default_alpha", deserialize_with = "de_bound_alpha")]
    pub alpha: UserBoundValue<f32>,
    #[serde(default = "default_brightness", deserialize_with = "de_bound_alpha")]
    pub brightness: UserBoundValue<f32>,
    #[serde(default = "default_color", deserialize_with = "de_bound_one_vec")]
    pub color: UserBoundValue<String>,
    #[serde(
        default,
        rename = "colorBlendMode",
        deserialize_with = "de_unbound_i32"
    )]
    pub color_blend_mode: Option<i32>,
    #[serde(default, rename = "parallaxDepth", deserialize_with = "unbound")]
    pub parallax_depth: Option<String>,

    // Layer kind payloads
    #[serde(default, deserialize_with = "unbound")]
    pub image: Option<String>,
    /// 3D model objects: VFS path of a static `.mdl` mesh.
    #[serde(default, deserialize_with = "unbound")]
    pub model: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    pub particle: Option<String>,
    #[serde(default, deserialize_with = "de_sound_list")]
    pub sound: Option<Vec<String>>,
    #[serde(default, deserialize_with = "unbound")]
    pub playbackmode: Option<String>,
    /// Raw authored `playbackmode` (see [`de_playbackmode_raw`]):
    /// bound forms are preserved verbatim for live resolution by
    /// planning; not re-serialized (the typed field above carries the
    /// authored default).
    #[serde(
        default,
        alias = "playbackmode",
        deserialize_with = "de_playbackmode_raw",
        skip_serializing
    )]
    pub playbackmode_raw: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "bound_option")]
    pub volume: Option<UserBoundValue<f32>>,
    #[serde(default, deserialize_with = "unbound")]
    pub mintime: Option<f32>,
    #[serde(default, deserialize_with = "unbound")]
    pub maxtime: Option<f32>,
    #[serde(default, deserialize_with = "bound_option")]
    pub text: Option<UserBoundValue<String>>,
    /// Text layers: font size in scene units.
    #[serde(default, deserialize_with = "bound_option")]
    pub pointsize: Option<UserBoundValue<f32>>,
    /// Text layers: `systemfont_*` name or a VFS path to a `.ttf`/`.otf`.
    #[serde(default, deserialize_with = "unbound")]
    pub font: Option<String>,
    /// Text layers: `left` / `center` / `right`.
    #[serde(default, deserialize_with = "unbound")]
    pub horizontalalign: Option<String>,
    /// Text layers: `top` / `center` / `bottom`.
    #[serde(default, deserialize_with = "unbound")]
    pub verticalalign: Option<String>,
    /// Text layers: where the text box hangs from `origin` (`none` = follow the text alignment).
    #[serde(default, deserialize_with = "unbound")]
    pub anchor: Option<String>,
    /// Text layers: inner margin in scene units, usually `"x y"` (like `origin`/`scale`), but
    /// some scenes store a single scalar number applied to every component.
    #[serde(default, deserialize_with = "bound_option")]
    pub padding: Option<UserBoundValue<FlexibleVecString>>,
    #[serde(
        default,
        rename = "animationlayers",
        deserialize_with = "tolerant_list"
    )]
    pub animation_layers: Vec<ScenePuppetAnimation>,
    #[serde(default, deserialize_with = "effects_or_empty")]
    pub effects: Vec<SceneEffectRef>,
    /// Particle layers: per-instance overrides (`count`, `rate`, `size`, `alpha`, `lifetime`,
    /// `speed`, `colorn`, `brightness`); values may be bound to user properties.
    #[serde(default, deserialize_with = "opt_value_map")]
    pub instanceoverride: Option<HashMap<String, serde_json::Value>>,
}

impl Default for SceneObject {
    fn default() -> Self {
        Self {
            id: None,
            parent: None,
            name: String::new(),
            visible: default_visible(),
            origin: default_origin(),
            scale: default_scale(),
            angles: default_angles(),
            size: None,
            alignment: None,
            copybackground: None,
            alpha: default_alpha(),
            brightness: default_brightness(),
            color: default_color(),
            color_blend_mode: None,
            parallax_depth: None,
            image: None,
            model: None,
            particle: None,
            sound: None,
            playbackmode: None,
            playbackmode_raw: None,
            volume: None,
            mintime: None,
            maxtime: None,
            text: None,
            pointsize: None,
            font: None,
            horizontalalign: None,
            verticalalign: None,
            anchor: None,
            padding: None,
            animation_layers: Vec::new(),
            effects: Vec::new(),
            instanceoverride: None,
        }
    }
}

/// Deserialization helper for [`SceneObject`]: identical field set
/// and tolerant per-field deserializers, except the single authored
/// `playbackmode` key feeds `playbackmode_raw` (alias) and the typed
/// `playbackmode` is derived from that raw form in the conversion
/// below. A derived struct cannot do this with two fields on one key
/// (serde assigns the key to the first matching field only), which is
/// why `SceneObject`'s `Deserialize` is implemented manually through
/// this helper.
#[derive(Deserialize)]
struct SceneObjectHelper {
    #[serde(default, deserialize_with = "de_unbound_i32")]
    id: Option<i32>,
    #[serde(default, deserialize_with = "de_unbound_i32")]
    parent: Option<i32>,
    #[serde(default, deserialize_with = "de_empty_string")]
    name: String,
    #[serde(default = "default_visible", deserialize_with = "de_bound_visible")]
    visible: UserBoundValue<bool>,
    #[serde(default = "default_origin", deserialize_with = "de_bound_zero_vec")]
    origin: UserBoundValue<String>,
    #[serde(default = "default_scale", deserialize_with = "de_bound_one_vec")]
    scale: UserBoundValue<String>,
    #[serde(default = "default_angles", deserialize_with = "de_bound_zero_vec")]
    angles: UserBoundValue<String>,
    #[serde(default, deserialize_with = "bound_option")]
    size: Option<UserBoundValue<String>>,
    #[serde(default, deserialize_with = "unbound")]
    alignment: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    copybackground: Option<bool>,
    #[serde(default = "default_alpha", deserialize_with = "de_bound_alpha")]
    alpha: UserBoundValue<f32>,
    #[serde(default = "default_brightness", deserialize_with = "de_bound_alpha")]
    brightness: UserBoundValue<f32>,
    #[serde(default = "default_color", deserialize_with = "de_bound_one_vec")]
    color: UserBoundValue<String>,
    #[serde(
        default,
        rename = "colorBlendMode",
        deserialize_with = "de_unbound_i32"
    )]
    color_blend_mode: Option<i32>,
    #[serde(default, rename = "parallaxDepth", deserialize_with = "unbound")]
    parallax_depth: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    image: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    model: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    particle: Option<String>,
    #[serde(default, deserialize_with = "de_sound_list")]
    sound: Option<Vec<String>>,
    #[serde(
        default,
        alias = "playbackmode",
        deserialize_with = "de_playbackmode_raw"
    )]
    playbackmode_raw: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "bound_option")]
    volume: Option<UserBoundValue<f32>>,
    #[serde(default, deserialize_with = "unbound")]
    mintime: Option<f32>,
    #[serde(default, deserialize_with = "unbound")]
    maxtime: Option<f32>,
    #[serde(default, deserialize_with = "bound_option")]
    text: Option<UserBoundValue<String>>,
    #[serde(default, deserialize_with = "bound_option")]
    pointsize: Option<UserBoundValue<f32>>,
    #[serde(default, deserialize_with = "unbound")]
    font: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    horizontalalign: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    verticalalign: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    anchor: Option<String>,
    #[serde(default, deserialize_with = "bound_option")]
    padding: Option<UserBoundValue<FlexibleVecString>>,
    #[serde(
        default,
        rename = "animationlayers",
        deserialize_with = "tolerant_list"
    )]
    animation_layers: Vec<ScenePuppetAnimation>,
    #[serde(default, deserialize_with = "effects_or_empty")]
    effects: Vec<SceneEffectRef>,
    #[serde(default, deserialize_with = "opt_value_map")]
    instanceoverride: Option<HashMap<String, serde_json::Value>>,
}

impl<'de> Deserialize<'de> for SceneObject {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let helper = SceneObjectHelper::deserialize(deserializer)?;
        Ok(Self {
            id: helper.id,
            parent: helper.parent,
            name: helper.name,
            visible: helper.visible,
            origin: helper.origin,
            scale: helper.scale,
            angles: helper.angles,
            size: helper.size,
            alignment: helper.alignment,
            copybackground: helper.copybackground,
            alpha: helper.alpha,
            brightness: helper.brightness,
            color: helper.color,
            color_blend_mode: helper.color_blend_mode,
            parallax_depth: helper.parallax_depth,
            image: helper.image,
            model: helper.model,
            particle: helper.particle,
            sound: helper.sound,
            playbackmode: playbackmode_typed_from_raw(&helper.playbackmode_raw),
            playbackmode_raw: helper.playbackmode_raw,
            volume: helper.volume,
            mintime: helper.mintime,
            maxtime: helper.maxtime,
            text: helper.text,
            pointsize: helper.pointsize,
            font: helper.font,
            horizontalalign: helper.horizontalalign,
            verticalalign: helper.verticalalign,
            anchor: helper.anchor,
            padding: helper.padding,
            animation_layers: helper.animation_layers,
            effects: helper.effects,
            instanceoverride: helper.instanceoverride,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenePuppetAnimation {
    #[serde(default, deserialize_with = "de_i32_zero")]
    pub animation: i32,
    #[serde(default = "default_visible", deserialize_with = "de_bound_visible")]
    pub visible: UserBoundValue<bool>,
    #[serde(default = "default_alpha", deserialize_with = "de_bound_alpha")]
    pub blend: UserBoundValue<f32>,
    #[serde(default = "default_alpha", deserialize_with = "de_bound_alpha")]
    pub rate: UserBoundValue<f32>,
    #[serde(default, deserialize_with = "de_bool_false")]
    pub additive: bool,
}
impl Default for ScenePuppetAnimation {
    fn default() -> Self {
        Self {
            animation: 0,
            visible: default_visible(),
            blend: default_alpha(),
            rate: default_alpha(),
            additive: false,
        }
    }
}
fn default_visible() -> UserBoundValue<bool> {
    UserBoundValue::Plain(true)
}
fn default_origin() -> UserBoundValue<String> {
    UserBoundValue::Plain("0 0 0".into())
}
fn default_scale() -> UserBoundValue<String> {
    UserBoundValue::Plain("1 1 1".into())
}
fn default_angles() -> UserBoundValue<String> {
    UserBoundValue::Plain("0 0 0".into())
}
fn default_alpha() -> UserBoundValue<f32> {
    UserBoundValue::Plain(1.0)
}
fn default_brightness() -> UserBoundValue<f32> {
    UserBoundValue::Plain(1.0)
}
fn default_color() -> UserBoundValue<String> {
    UserBoundValue::Plain("1 1 1".into())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneEffectRef {
    // A missing (or present-null/non-string) effect file/name no longer aborts the
    // scene or drops the whole effect: the entry carries the empty default, like a
    // missing field (and is skipped by tolerant `effects` parsing if malformed otherwise).
    #[serde(default, deserialize_with = "de_empty_string")]
    pub file: String,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub name: String,
    #[serde(default = "default_visible", deserialize_with = "de_bound_visible")]
    pub visible: UserBoundValue<bool>,
    #[serde(default, deserialize_with = "tolerant_list")]
    pub passes: Vec<ScenePassOverride>,
}

impl Default for SceneEffectRef {
    fn default() -> Self {
        Self {
            file: String::new(),
            name: String::new(),
            visible: default_visible(),
            passes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScenePassOverride {
    #[serde(default, deserialize_with = "combos_map")]
    pub combos: HashMap<String, i32>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub constantshadervalues: HashMap<String, UserBoundValue<serde_json::Value>>,
    #[serde(default, deserialize_with = "texture_slots")]
    pub textures: Vec<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelJsonFile {
    #[serde(default, deserialize_with = "de_empty_string")]
    pub material: String,
    #[serde(default, deserialize_with = "unbound")]
    pub puppet: Option<String>,
    #[serde(default, deserialize_with = "de_model_dim")]
    pub width: Option<i32>,
    #[serde(default, deserialize_with = "de_model_dim")]
    pub height: Option<i32>,
    #[serde(default, deserialize_with = "unbound")]
    pub autosize: Option<bool>,
    #[serde(default, deserialize_with = "unbound")]
    pub fullscreen: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectFile {
    #[serde(default, deserialize_with = "de_empty_string")]
    pub name: String,
    #[serde(default, deserialize_with = "tolerant_list")]
    pub fbos: Vec<EffectFboSpec>,
    #[serde(default, deserialize_with = "tolerant_list")]
    pub passes: Vec<EffectPassSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectFboSpec {
    #[serde(default, deserialize_with = "de_empty_string")]
    pub name: String,
    #[serde(default = "default_scale_u32", deserialize_with = "de_scale_u32")]
    pub scale: u32,
    #[serde(default, deserialize_with = "de_empty_string")]
    pub format: String,
}
impl Default for EffectFboSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            scale: default_scale_u32(),
            format: String::new(),
        }
    }
}
fn default_scale_u32() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectPassSpec {
    #[serde(default, deserialize_with = "unbound")]
    pub material: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    pub command: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    pub target: Option<String>,
    #[serde(default, deserialize_with = "unbound")]
    pub source: Option<String>,
    #[serde(default, deserialize_with = "bind_slots")]
    pub bind: Vec<EffectBindSlot>,
}

impl Default for EffectPassSpec {
    fn default() -> Self {
        Self {
            material: None,
            command: None,
            target: None,
            source: None,
            bind: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectBindSlot {
    #[serde(default, deserialize_with = "de_empty_string")]
    pub name: String,
    #[serde(default, deserialize_with = "de_usize_zero")]
    pub index: usize,
}

impl Default for EffectBindSlot {
    fn default() -> Self {
        Self {
            name: String::new(),
            index: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaterialFile {
    #[serde(default, deserialize_with = "tolerant_list")]
    pub passes: Vec<MaterialPassSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaterialPassSpec {
    #[serde(default, deserialize_with = "de_empty_string")]
    pub shader: String,
    #[serde(default = "default_blending", deserialize_with = "de_blending_str")]
    pub blending: String,
    #[serde(default = "default_disabled", deserialize_with = "de_disabled_str")]
    pub depthtest: String,
    #[serde(default = "default_disabled", deserialize_with = "de_disabled_str")]
    pub depthwrite: String,
    #[serde(default = "default_cull_nocull", deserialize_with = "de_nocull_str")]
    pub cullmode: String,
    #[serde(default, deserialize_with = "texture_slots")]
    pub textures: Vec<Option<String>>,
    #[serde(default, deserialize_with = "combos_map")]
    pub combos: HashMap<String, i32>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub constantshadervalues: HashMap<String, serde_json::Value>,
}
impl Default for MaterialPassSpec {
    fn default() -> Self {
        Self {
            shader: String::new(),
            blending: default_blending(),
            depthtest: default_disabled(),
            depthwrite: default_disabled(),
            cullmode: default_cull_nocull(),
            textures: Vec::new(),
            combos: HashMap::new(),
            constantshadervalues: HashMap::new(),
        }
    }
}
fn default_blending() -> String {
    "normal".into()
}
fn default_disabled() -> String {
    "disabled".into()
}
fn default_cull_nocull() -> String {
    "nocull".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SCENE: &str = r#"{
        "camera": { "center": "0.00000 0.00000 -1.00000", "eye": "0.00000 0.00000 0.00000", "up": "0.00000 1.00000 0.00000" },
        "general": {
            "ambientcolor": "0.30000 0.30000 0.30000",
            "bloom": false,
            "bloomstrength": 2,
            "bloomthreshold": 0.65,
            "camerafade": true,
            "cameraparallax": { "user": "parallax", "value": true },
            "cameraparallaxamount": 0.5,
            "cameraparallaxdelay": 0.1,
            "cameraparallaxmouseinfluence": 0.3,
            "clearcolor": "0.70000 0.70000 0.70000",
            "orthogonalprojection": { "height": 1440, "width": 2560 },
            "skylightcolor": "0.30000 0.30000 0.30000",
            "zoom": 1
        },
        "objects": [
            {
                "id": 12,
                "name": "Background",
                "image": "models/background.json",
                "origin": "1280.00000 720.00000 0.00000",
                "scale": "1.00000 1.00000 1.00000",
                "angles": "0.00000 0.00000 0.00000",
                "size": "2560.00000 1440.00000",
                "alignment": "center",
                "alpha": { "user": "opacity_slider", "value": 1.0 },
                "color": { "user": "tint", "value": "1.00000 1.00000 1.00000" },
                "colorBlendMode": 0,
                "parallaxDepth": "1.00000 1.00000",
                "visible": { "user": { "name": "weather_mode", "condition": "2" }, "value": true },
                "copybackground": true,
                "effects": [
                    {
                        "file": "effects/shake/effect.json",
                        "id": 13,
                        "name": "",
                        "visible": { "user": "enable_shake", "value": false },
                        "passes": [
                            {
                                "id": 14,
                                "combos": { "NOISE": 1 },
                                "constantshadervalues": {
                                    "speed": 2.0,
                                    "strength": { "user": "shake_strength", "value": 0.1 }
                                },
                                "textures": [null, "noise"]
                            }
                        ]
                    }
                ]
            },
            {
                "id": 20,
                "name": "Rain",
                "sound": ["sounds/rain.mp3", "sounds/rain2.mp3"],
                "playbackmode": "random",
                "volume": { "user": "rain_volume", "value": 0.8 },
                "mintime": 0,
                "maxtime": 10,
                "startsilent": false
            },
            {
                "id": 30,
                "name": "Spark",
                "particle": "particles/sparks.json",
                "origin": { "script": "'use strict'; export function update(value) { return value; }", "value": "960 540 0" }
            }
        ],
        "version": 3
    }"#;

    #[test]
    fn parses_realistic_scene_json() {
        let scene = parse_scene_json(SCENE).unwrap();
        assert_eq!(scene.camera.center, "0.00000 0.00000 -1.00000");
        assert_eq!(scene.general.orthogonalprojection.width, 2560.0);
        assert_eq!(scene.general.orthogonalprojection.height, 1440.0);
        assert_eq!(
            scene.general.clearcolor.default_value(),
            "0.70000 0.70000 0.70000"
        );
        assert_eq!(
            scene
                .general
                .bloomstrength
                .as_ref()
                .map(|v| *v.default_value()),
            Some(2.0)
        );
        let parallax = scene.general.cameraparallax.as_ref().unwrap();
        assert_eq!(parallax.user_property_name(), Some("parallax"));
        assert_eq!(scene.objects.len(), 3);

        let bg = &scene.objects[0];
        assert_eq!(bg.id, Some(12));
        assert_eq!(bg.image.as_deref(), Some("models/background.json"));
        assert_eq!(bg.color_blend_mode, Some(0));
        assert_eq!(bg.parallax_depth.as_deref(), Some("1.00000 1.00000"));
        assert_eq!(bg.alignment.as_deref(), Some("center"));
        let fx = &bg.effects[0];
        assert_eq!(fx.file, "effects/shake/effect.json");
        let pass = &fx.passes[0];
        assert_eq!(pass.combos.get("NOISE"), Some(&1));
        assert_eq!(pass.textures, vec![None, Some("noise".to_string())]);
        assert_eq!(
            pass.constantshadervalues["speed"].default_value(),
            &json!(2.0)
        );
        assert_eq!(
            pass.constantshadervalues["strength"].user_property_name(),
            Some("shake_strength")
        );

        let rain = &scene.objects[1];
        assert_eq!(rain.sound.as_ref().unwrap().len(), 2);
        assert_eq!(rain.playbackmode.as_deref(), Some("random"));
        assert_eq!(rain.maxtime, Some(10.0));
        assert_eq!(*rain.volume.as_ref().unwrap().default_value(), 0.8);

        let spark = &scene.objects[2];
        assert_eq!(spark.particle.as_deref(), Some("particles/sparks.json"));
        assert!(spark
            .origin
            .script()
            .unwrap()
            .contains("export function update"));
        assert_eq!(spark.origin.default_value(), "960 540 0");
    }

    #[test]
    fn missing_fields_use_spec_defaults() {
        let scene =
            parse_scene_json(r#"{ "general": {}, "objects": [ { "name": "x" } ] }"#).unwrap();
        assert_eq!(scene.camera.center, "0 0 0");
        assert_eq!(scene.camera.eye, "0 0 1");
        assert_eq!(scene.camera.up, "0 1 0");
        let proj = &scene.general.orthogonalprojection;
        assert_eq!(
            (proj.width, proj.height, proj.auto),
            (1920.0, 1080.0, false)
        );
        assert_eq!(scene.general.clearcolor.default_value(), "0 0 0");
        assert!(scene.general.cameraparallax.is_none());

        let obj = &scene.objects[0];
        assert!(*obj.visible.default_value());
        assert_eq!(obj.origin.default_value(), "0 0 0");
        assert_eq!(obj.scale.default_value(), "1 1 1");
        assert_eq!(obj.angles.default_value(), "0 0 0");
        assert_eq!(*obj.alpha.default_value(), 1.0);
        assert_eq!(*obj.brightness.default_value(), 1.0);
        assert_eq!(obj.color.default_value(), "1 1 1");
        assert!(obj.effects.is_empty() && obj.sound.is_none() && obj.image.is_none());

        let null_proj =
            parse_scene_json(r#"{ "general": { "orthogonalprojection": null } }"#).unwrap();
        assert_eq!(null_proj.general.orthogonalprojection.width, 1920.0);
        let auto_proj =
            parse_scene_json(r#"{ "general": { "orthogonalprojection": { "auto": true } } }"#)
                .unwrap();
        assert!(auto_proj.general.orthogonalprojection.auto);

        // Regression (3233141951 & co.): plain fields written as user-property bindings.
        let bound = parse_scene_json(
            r#"{ "general": {}, "objects": [ { "name": "x",
                "parallaxDepth": { "user": "depth", "value": "0.5 0.5" },
                "alignment": { "user": "a", "value": "topleft" },
                "colorBlendMode": { "value": 2 }, "font": null } ] }"#,
        )
        .unwrap();
        let o = &bound.objects[0];
        assert_eq!(o.parallax_depth.as_deref(), Some("0.5 0.5"));
        assert_eq!(o.alignment.as_deref(), Some("topleft"));
        assert_eq!(o.color_blend_mode, Some(2));
        assert_eq!(o.font, None);
        assert_eq!(auto_proj.general.orthogonalprojection.height, 1080.0);
    }

    #[test]
    fn null_and_wrong_typed_bound_fields_take_field_defaults() {
        // null alpha/visible/origin must give the FIELD defaults (1.0/true/"0 0 0"),
        // not T::default (0.0/false/"").
        let scene = parse_scene_json(
            r#"{ "camera": null, "general": null, "objects": [ { "name": "x",
                "alpha": null, "visible": null, "origin": null,
                "brightness": "bogus", "scale": 42,
                "effects": [ { "name": "no-file", "passes": null },
                              { "file": "effects/a/effect.json", "passes": [ { "combos": null, "constantshadervalues": null, "textures": null } ] } ] } ] }"#,
        )
        .unwrap();
        assert_eq!(scene.camera.eye, "0 0 1");
        let o = &scene.objects[0];
        assert_eq!(*o.alpha.default_value(), 1.0);
        assert!(*o.visible.default_value());
        assert_eq!(o.origin.default_value(), "0 0 0");
        assert_eq!(*o.brightness.default_value(), 1.0);
        assert_eq!(o.scale.default_value(), "1 1 1");
        assert_eq!(o.effects.len(), 2);
        assert_eq!(o.effects[0].file, "");
        assert!(o.effects[0].passes.is_empty());
        assert!(o.effects[1].passes[0].combos.is_empty());
        assert!(o.effects[1].passes[0].textures.is_empty());
        // Null top-level sections parse as defaults.
        let empty =
            parse_scene_json(r#"{ "camera": null, "general": null, "objects": null }"#).unwrap();
        assert!(empty.objects.is_empty());
        assert_eq!(empty.general.orthogonalprojection.width, 1920.0);
        // 1e39 into an f32 bound falls back to the field default, not inf.
        let huge =
            parse_scene_json(r#"{ "general": {}, "objects": [ { "name": "x", "alpha": 1e39 } ] }"#)
                .unwrap();
        assert_eq!(*huge.objects[0].alpha.default_value(), 1.0);
    }

    #[test]
    fn scalar_conditions_and_numeric_string_matching() {
        // Numeric/bool condition scalars are accepted.
        let bound: UserBoundValue<bool> = serde_json::from_value(
            json!({ "user": { "name": "mode", "condition": 2 }, "value": true }),
        )
        .unwrap();
        let props = parse_user_properties(r#"{ "mode": 2 }"#).unwrap();
        assert!(resolve_bound_bool(&bound, &props));
        let bound: UserBoundValue<bool> = serde_json::from_value(
            json!({ "user": { "name": "flag", "condition": true }, "value": false }),
        )
        .unwrap();
        let props = parse_user_properties(r#"{ "flag": true }"#).unwrap();
        assert!(resolve_bound_bool(&bound, &props));
        // Numeric strings normalize: "2.0" matches condition "2".
        assert!(condition_matches(&json!("2.0"), "2"));
        assert!(condition_matches(&json!("2"), "2.0"));
        assert!(!condition_matches(&json!("3.0"), "2"));
        // "inf" as a String value resolves for String targets (not rejected as overflow),
        // while an f32 target falls back to the bound default.
        let text_bound: UserBoundValue<String> =
            serde_json::from_value(json!({ "user": "label", "value": "d" })).unwrap();
        let props = parse_user_properties(r#"{ "label": "inf" }"#).unwrap();
        assert_eq!(resolve_bound_value(&text_bound, &props), "inf");
        let num_bound: UserBoundValue<f32> =
            serde_json::from_value(json!({ "user": "k", "value": 0.5 })).unwrap();
        let props = parse_user_properties(r#"{ "k": "inf" }"#).unwrap();
        assert_eq!(resolve_bound_value(&num_bound, &props), 0.5);
        let props = parse_user_properties(r#"{ "k": 1e39 }"#).unwrap();
        assert_eq!(resolve_bound_value(&num_bound, &props), 0.5);
        // f64 targets keep 1e39 exactly (finite).
        let wide: UserBoundValue<f64> =
            serde_json::from_value(json!({ "user": "k", "value": 0.5 })).unwrap();
        assert_eq!(resolve_bound_value(&wide, &props), 1e39);
        // Null user value falls back to the JSON binding default.
        let props = parse_user_properties(r#"{ "label": null }"#).unwrap();
        assert_eq!(
            resolve_json_binding(&json!({ "user": "label", "value": "dflt" }), &props),
            json!("dflt")
        );
        // Slot-preserving vector parsing: bogus middle token stays NaN in its slot.
        let comps = parse_vec_components("960 bogus 0");
        assert_eq!(comps[0], 960.0);
        assert!(comps[1].is_nan());
        assert_eq!(comps[2], 0.0);
    }

    #[test]
    fn round51_binding_objects_tolerate_extra_keys_and_sole_arrays() {
        // Unknown extra keys on a binding object: `user`/`script`
        // presence decides — the object is a binding, not data.
        let bound: UserBoundValue<f32> = serde_json::from_value(
            json!({ "user": "k", "value": 0.5, "extra": 1, "another": { "x": 2 } }),
        )
        .unwrap();
        let UserBoundValue::Bound { user, value, .. } = &bound else {
            panic!("extra-key user object must parse as Bound, got {bound:?}");
        };
        assert!(matches!(user, Some(UserConditionSpec::PropertyName(n)) if n == "k"));
        assert_eq!(*value, 0.5);
        let props = parse_user_properties(r#"{ "k": 0.25 }"#).unwrap();
        assert_eq!(resolve_bound_value(&bound, &props), 0.25);

        // Extra-key SCRIPT binding through the JSON resolver: the
        // authored value is extracted by presence of `script`.
        assert_eq!(
            resolve_json_binding(
                &json!({ "script": "opacity()", "value": 0.5, "extra": 1 }),
                &props,
            ),
            json!(0.5)
        );

        // Sole-array authored user/script specs unwrap in parse_bound.
        let bound: UserBoundValue<f32> =
            serde_json::from_value(json!({ "user": ["k"], "value": 0.5 })).unwrap();
        let UserBoundValue::Bound { user, .. } = &bound else {
            panic!("sole-array user spec must parse as Bound");
        };
        assert!(matches!(user, Some(UserConditionSpec::PropertyName(n)) if n == "k"));
        assert_eq!(resolve_bound_value(&bound, &props), 0.25);

        let bound: UserBoundValue<f32> = serde_json::from_value(
            json!({ "user": [{ "name": "k", "condition": "2" }], "value": 0.5 }),
        )
        .unwrap();
        let UserBoundValue::Bound { user, .. } = &bound else {
            panic!("sole-array conditional spec must parse as Bound");
        };
        assert!(matches!(
            user,
            Some(UserConditionSpec::Conditional { name, condition: Some(c) })
                if name == "k" && c == "2"
        ));

        let bound: UserBoundValue<f32> =
            serde_json::from_value(json!({ "script": ["opacity()"], "value": 0.5 })).unwrap();
        let UserBoundValue::Bound { script, .. } = &bound else {
            panic!("sole-array script spec must parse as Bound");
        };
        assert_eq!(script.as_deref(), Some("opacity()"));
    }

    #[test]
    fn round52_sole_array_of_value_wrapped_user_and_script() {
        let props = parse_user_properties(r#"{ "k": 0.25 }"#).unwrap();
        // Sole-array-of-value-wrapped user spec (parse_bound leg).
        let bound: UserBoundValue<f32> =
            serde_json::from_value(json!({ "user": [{ "value": "k" }], "value": 0.5 })).unwrap();
        let UserBoundValue::Bound { user, .. } = &bound else {
            panic!("sole-array-of-value-wrapped user spec must parse as Bound");
        };
        assert!(matches!(user, Some(UserConditionSpec::PropertyName(n)) if n == "k"));
        assert_eq!(resolve_bound_value(&bound, &props), 0.25);

        // Sole-array-of-value-wrapped script spec.
        let bound: UserBoundValue<f32> =
            serde_json::from_value(json!({ "script": [{ "value": "opacity()" }], "value": 0.5 }))
                .unwrap();
        let UserBoundValue::Bound { script, .. } = &bound else {
            panic!("sole-array-of-value-wrapped script spec must parse as Bound");
        };
        assert_eq!(script.as_deref(), Some("opacity()"));

        // Scalar failure paths: sole-array authored scalars recover
        // in bound_value_or_depth (plain + authored-value legs) and
        // in authored_convertible (bound_option leg).
        let bound: UserBoundValue<f32> = serde_json::from_value(json!(["0.75"])).unwrap();
        assert_eq!(*bound.default_value(), 0.75);
        let bound: UserBoundValue<f32> =
            serde_json::from_value(json!({ "user": "k", "value": [[0.75]] })).unwrap();
        assert_eq!(*bound.default_value(), 0.75);
        let opt: Option<UserBoundValue<f32>> =
            serde_json::from_value(json!({ "user": "k", "value": [{ "value": 0.75 }] })).unwrap();
        assert!(opt.is_some_and(|b| *b.default_value() == 0.75));

        // resolve_json_binding_depth: sole-array entries unwrap to
        // the binding, sole-array defaults unwrap to the scalar,
        // and a sole-array-of-value-wrapped user spec resolves.
        assert_eq!(
            resolve_json_binding(&json!([{ "user": "k", "value": 0.5 }]), &props),
            json!(0.25)
        );
        assert_eq!(
            resolve_json_binding(&json!({ "user": [{ "value": "k" }], "value": 0.5 }), &props),
            json!(0.25)
        );
        assert_eq!(
            resolve_json_binding(&json!({ "user": "missing", "value": [[0.5]] }), &props),
            json!(0.5)
        );
        assert_eq!(
            resolve_json_binding(
                &json!({ "user": "missing", "value": [{ "user": "k", "value": 0.5 }] }),
                &props,
            ),
            json!(0.25)
        );
    }

    #[test]
    fn round53_sole_array_scalars_cross_wrappers_and_bare_object_lists() {
        // tolerant_int_value: sole-element arrays unwrap composed with
        // `value` objects in either order; multi-element arrays fail.
        assert_eq!(tolerant_int_value::<i32>(&json!([12])), Some(12));
        assert_eq!(tolerant_int_value::<i32>(&json!([[12]])), Some(12));
        assert_eq!(tolerant_int_value::<i32>(&json!([{"value": 12}])), Some(12));
        assert_eq!(tolerant_int_value::<i32>(&json!({"value": [12]})), Some(12));
        assert_eq!(tolerant_int_value::<i32>(&json!([1, 2])), None);
        // …and through a tolerant-int caller (bind index guard).
        let effect = parse_effect_json(
            r#"{"passes":[{"material":"m","bind":[{"name":"g_Texture2","index":[2]}]}]}"#,
        )
        .unwrap();
        assert_eq!(effect.passes[0].bind.len(), 1);
        assert_eq!(effect.passes[0].bind[0].index, 2);

        // de_condition_name sole-array forms (conditional name).
        let spec: UserConditionSpec =
            serde_json::from_value(json!({ "name": ["mode"], "condition": "2" })).unwrap();
        assert!(matches!(
            spec,
            UserConditionSpec::Conditional { ref name, .. } if name == "mode"
        ));
        let spec: UserConditionSpec = serde_json::from_value(
            json!({ "name": {"value": ["mode"], "extra": 1}, "condition": [2] }),
        )
        .unwrap();
        assert!(matches!(
            spec,
            UserConditionSpec::Conditional { ref name, condition: Some(ref c) }
                if name == "mode" && c == "2"
        ));

        // parse_bound cross sole-array-after-failure (user + script legs):
        // a multi-key wrapper whose `value` member is a sole-element array.
        let props = parse_user_properties(r#"{ "k": 0.25 }"#).unwrap();
        let bound: UserBoundValue<f32> =
            serde_json::from_value(json!({ "user": {"value": ["k"], "extra": 1}, "value": 0.5 }))
                .unwrap();
        assert_eq!(resolve_bound_value(&bound, &props), 0.25);
        let bound: UserBoundValue<f32> = serde_json::from_value(
            json!({ "script": {"value": ["opacity()"], "extra": 1}, "value": 0.5 }),
        )
        .unwrap();
        let UserBoundValue::Bound { script, .. } = &bound else {
            panic!("cross-wrapped script spec must parse as Bound, got {bound:?}");
        };
        assert_eq!(script.as_deref(), Some("opacity()"));

        // Bare-object single-entry lists (tolerant_list / effects / binds):
        // one authored object without array brackets is a one-entry list;
        // an empty object stays empty (no entry carried).
        let scene = parse_scene_json(r#"{"objects":{"name":"solo"}}"#).unwrap();
        assert_eq!(scene.objects.len(), 1);
        assert_eq!(scene.objects[0].name, "solo");
        let scene = parse_scene_json(r#"{"objects":{}}"#).unwrap();
        assert!(scene.objects.is_empty());
        let scene =
            parse_scene_json(r#"{"objects":[{"name":"x","effects":{"file":"e1.json"}}]}"#).unwrap();
        assert_eq!(scene.objects[0].effects.len(), 1);
        assert_eq!(scene.objects[0].effects[0].file, "e1.json");
        let effect = parse_effect_json(
            r#"{"passes":{"material":"m.json","bind":{"name":"g_Texture1","index":1}}}"#,
        )
        .unwrap();
        assert_eq!(effect.passes.len(), 1);
        assert_eq!(effect.passes[0].material.as_deref(), Some("m.json"));
        assert_eq!(effect.passes[0].bind.len(), 1);
        assert_eq!(effect.passes[0].bind[0].index, 1);
    }

    #[test]
    fn unknown_fields_are_tolerated() {
        let scene = parse_scene_json(
            r#"{ "general": { "futureflag": [1, 2], "zoom": 2 }, "extra": { "a": 1 },
                 "objects": [ { "name": "x", "instanceoverride": { "id": 1 }, "locktransforms": true } ] }"#,
        )
        .unwrap();
        assert_eq!(scene.objects[0].name, "x");
    }

    #[test]
    fn round56_sole_flatten_and_list_field_gates() {
        // effects_or_empty sole-flatten gate: a sole element carrying
        // real SceneEffectRef data beside its `value` member is ONE
        // entry (the outer effect), not a wrapper around the inner
        // list — flattening would discard it.
        let scene = parse_scene_json(
            r#"{"objects":[{"name":"o","effects":[
                {"value":[{"file":"inner.json"}],"file":"outer.json","name":"outer"}
            ]}]}"#,
        )
        .unwrap();
        assert_eq!(scene.objects[0].effects.len(), 1);
        assert_eq!(scene.objects[0].effects[0].file, "outer.json");
        // …while a bare sole wrapper still flattens to its list.
        let scene = parse_scene_json(
            r#"{"objects":[{"name":"o","effects":[
                {"value":[{"file":"inner.json"}],"extra":1}
            ]}]}"#,
        )
        .unwrap();
        assert_eq!(scene.objects[0].effects.len(), 1);
        assert_eq!(scene.objects[0].effects[0].file, "inner.json");

        // bind_slots sole-flatten gate: same shape with index/name.
        let effect = parse_effect_json(
            r#"{"passes":[{"material":"m","bind":[
                {"value":[{"name":"g_Texture1","index":1}],"name":"g_Texture2","index":2}
            ]}]}"#,
        )
        .unwrap();
        assert_eq!(effect.passes[0].bind.len(), 1);
        assert_eq!(
            (
                effect.passes[0].bind[0].index,
                effect.passes[0].bind[0].name.as_str()
            ),
            (2, "g_Texture2")
        );
        let effect = parse_effect_json(
            r#"{"passes":[{"material":"m","bind":[
                {"value":[{"name":"g_Texture1","index":1}],"extra":1}
            ]}]}"#,
        )
        .unwrap();
        assert_eq!(effect.passes[0].bind.len(), 1);
        assert_eq!(effect.passes[0].bind[0].index, 1);

        // unwrap_list_field gate: a bare-object single entry carrying
        // a scalar `value` member beside its real keys keeps the
        // whole object (one entry) instead of collapsing to the
        // scalar and yielding an empty list.
        let scene = parse_scene_json(r#"{"objects":{"name":"solo","value":42}}"#).unwrap();
        assert_eq!(scene.objects.len(), 1);
        assert_eq!(scene.objects[0].name, "solo");
        let scene = parse_scene_json(
            r#"{"objects":[{"name":"x","effects":{"file":"e1.json","value":42}}]}"#,
        )
        .unwrap();
        assert_eq!(scene.objects[0].effects.len(), 1);
        assert_eq!(scene.objects[0].effects[0].file, "e1.json");

        // sole_root_unwrapped sole-value-map-is-data: a sole-element
        // array around a sole-`value` MAP that is data for a map
        // target keeps the map (entry literally named `value`).
        let map: std::collections::HashMap<String, serde_json::Value> =
            parse_value_first(r#"[{"value":123}]"#).unwrap();
        assert_eq!(map["value"], serde_json::json!(123));
        // …and a plain sole-element array around a map still unwraps.
        let map: std::collections::HashMap<String, serde_json::Value> =
            parse_value_first(r#"[{"a":1}]"#).unwrap();
        assert_eq!(map["a"], serde_json::json!(1));
    }

    #[test]
    fn text_layer_padding_is_a_vec2_string_not_a_scalar() {
        // WE stores text `padding` as an "x y" vector (like `origin`/`scale`), not a bare
        // number; a scene with a text layer failed to load entirely when this was typed as
        // `UserBoundValue<f32>`.
        let scene = parse_scene_json(
            r#"{ "general": {}, "objects": [ { "name": "t", "padding": "32.00000 32.00000" } ] }"#,
        )
        .unwrap();
        assert_eq!(
            scene.objects[0].padding.as_ref().unwrap().default_value().0,
            "32.00000 32.00000"
        );
    }

    #[test]
    fn text_layer_padding_also_accepts_a_bare_scalar() {
        let scene =
            parse_scene_json(r#"{ "general": {}, "objects": [ { "name": "t", "padding": 6 } ] }"#)
                .unwrap();
        assert_eq!(
            scene.objects[0].padding.as_ref().unwrap().default_value().0,
            "6"
        );
    }

    #[test]
    fn bound_bool_with_and_without_user_override() {
        let bound: UserBoundValue<bool> =
            serde_json::from_value(json!({ "user": "enable_shake", "value": false })).unwrap();
        let empty = UserPropertyMap::new();
        assert!(!resolve_bound_bool(&bound, &empty));

        let props = parse_user_properties(r#"{ "enable_shake": true }"#).unwrap();
        assert!(resolve_bound_bool(&bound, &props));

        // Full project.json property object form.
        let props =
            parse_user_properties(r#"{ "enable_shake": { "type": "bool", "value": true } }"#)
                .unwrap();
        assert!(resolve_bound_bool(&bound, &props));

        let plain: UserBoundValue<bool> = serde_json::from_value(json!(false)).unwrap();
        assert!(!resolve_bound_bool(&plain, &props));

        let no_user: UserBoundValue<bool> =
            serde_json::from_value(json!({ "value": true })).unwrap();
        assert!(resolve_bound_bool(&no_user, &props));
    }

    #[test]
    fn conditional_visibility_binding() {
        let bound: UserBoundValue<bool> = serde_json::from_value(
            json!({ "user": { "name": "weather_mode", "condition": "2" }, "value": true }),
        )
        .unwrap();
        assert!(resolve_bound_bool(&bound, &UserPropertyMap::new()));
        let rain = parse_user_properties(r#"{ "weather_mode": 2 }"#).unwrap();
        assert!(resolve_bound_bool(&bound, &rain));
        let rain_str = parse_user_properties(r#"{ "weather_mode": "2" }"#).unwrap();
        assert!(resolve_bound_bool(&bound, &rain_str));
        let snow = parse_user_properties(r#"{ "weather_mode": 1 }"#).unwrap();
        assert!(!resolve_bound_bool(&bound, &snow));
        // Present-but-unusable values (array, value-less project object)
        // are "no value": fall back to the binding default (true), not a
        // definitive condition mismatch (false).
        let arr = parse_user_properties(r#"{ "weather_mode": [2] }"#).unwrap();
        assert!(resolve_bound_bool(&bound, &arr));
        let obj = parse_user_properties(r#"{ "weather_mode": { "type": "combo" } }"#).unwrap();
        assert!(resolve_bound_bool(&bound, &obj));

        let no_cond: UserBoundValue<bool> =
            serde_json::from_value(json!({ "user": { "name": "flag" }, "value": true })).unwrap();
        let off = parse_user_properties(r#"{ "flag": false }"#).unwrap();
        assert!(!resolve_bound_bool(&no_cond, &off));
    }

    #[test]
    fn bound_values_resolve_against_user_properties() {
        let alpha: UserBoundValue<f32> =
            serde_json::from_value(json!({ "user": "opacity_slider", "value": 1.0 })).unwrap();
        assert_eq!(resolve_bound_value(&alpha, &UserPropertyMap::new()), 1.0);
        let props =
            parse_user_properties(r#"{ "opacity_slider": 0.25, "tint": "1 0 0", "bad": [] }"#)
                .unwrap();
        assert_eq!(resolve_bound_value(&alpha, &props), 0.25);
        let numeric_string = parse_user_properties(r#"{ "opacity_slider": "0.5" }"#).unwrap();
        assert_eq!(resolve_bound_value(&alpha, &numeric_string), 0.5);

        let tint: UserBoundValue<String> =
            serde_json::from_value(json!({ "user": "tint", "value": "1 1 1" })).unwrap();
        assert_eq!(resolve_bound_value(&tint, &props), "1 0 0");

        let mismatched: UserBoundValue<f32> =
            serde_json::from_value(json!({ "user": "bad", "value": 0.7 })).unwrap();
        assert_eq!(resolve_bound_value(&mismatched, &props), 0.7);

        let plain: UserBoundValue<f32> = serde_json::from_value(json!(0.3)).unwrap();
        assert_eq!(resolve_bound_value(&plain, &props), 0.3);

        let scripted: UserBoundValue<String> =
            serde_json::from_value(json!({ "script": "x", "value": "960 540 0" })).unwrap();
        assert_eq!(resolve_bound_value(&scripted, &props), "960 540 0");

        // T = Value: array/object user values are value-less (the
        // usable rule the bool/json resolvers apply) and must fall back
        // to the binding default instead of replacing it wholesale;
        // scalar user values still win.
        let raw: UserBoundValue<serde_json::Value> =
            serde_json::from_value(json!({ "user": "bad", "value": "default" })).unwrap();
        assert_eq!(
            resolve_bound_value(&raw, &props),
            serde_json::Value::String("default".to_string())
        );
        let scalar_props = parse_user_properties(r#"{ "bad": 7 }"#).unwrap();
        assert_eq!(
            resolve_bound_value(&raw, &scalar_props),
            serde_json::Value::Number(7.into())
        );
    }

    #[test]
    fn nested_bindings_resolve_through_authored_default_chain() {
        // Typed bound value: a nested binding in `value` resolves to
        // its authored default (not the field/T default) when no user
        // property supplies a live value.
        let bound: UserBoundValue<f32> = serde_json::from_value(
            json!({ "user": "missing_outer", "value": { "user": "missing_inner", "value": 0.25 } }),
        )
        .unwrap();
        assert_eq!(*bound.default_value(), 0.25);
        let empty = UserPropertyMap::new();
        assert_eq!(resolve_bound_value(&bound, &empty), 0.25);
        // The outer live property still wins over the authored chain.
        let props = parse_user_properties(r#"{ "missing_outer": 0.75 }"#).unwrap();
        assert_eq!(resolve_bound_value(&bound, &props), 0.75);
        // Raw resolver: the inner binding resolves against live props
        // when the outer property is absent.
        let mut props2 = UserPropertyMap::new();
        props2.insert("camfov".to_string(), json!(60));
        assert_eq!(
            resolve_json_binding(
                &json!({ "user": "missing", "value": { "user": "camfov", "value": 50 } }),
                &props2,
            ),
            json!(60)
        );
        assert_eq!(
            resolve_json_binding(
                &json!({ "user": "missing", "value": { "user": "also_missing", "value": 50 } }),
                &props2,
            ),
            json!(50)
        );
        // bound_option: a nested authored default that converts is
        // `Some`, not dropped to `None`.
        #[derive(serde::Deserialize)]
        struct Holder {
            #[serde(default, deserialize_with = "bound_option")]
            level: Option<UserBoundValue<f32>>,
            #[serde(default, deserialize_with = "unbound")]
            depth: Option<f32>,
            #[serde(default, deserialize_with = "de_model_dim")]
            width: Option<i32>,
        }
        let holder: Holder = serde_json::from_value(json!({
            "level": { "user": "x", "value": { "user": "y", "value": 2.5 } },
            "depth": { "user": "x", "value": { "value": 3.5 } },
            "width": { "value": { "user": "w", "value": 960 } }
        }))
        .unwrap();
        assert_eq!(holder.level.as_ref().unwrap().default_value(), &2.5);
        assert_eq!(holder.depth, Some(3.5));
        assert_eq!(holder.width, Some(960));
    }

    #[test]
    fn round48_condition_name_user_script_multi_key_failure_unwrap() {
        // `condition`/`name`: multi-key `{"value": …, "extra": …}`
        // wrappers failure-unwrap to their scalar `value` member.
        let spec: UserConditionSpec = serde_json::from_value(serde_json::json!({
            "name": {"value": "weather_mode", "extra": 1},
            "condition": {"value": "2", "extra": 1},
        }))
        .unwrap();
        match spec {
            UserConditionSpec::Conditional { name, condition } => {
                assert_eq!(name, "weather_mode");
                assert_eq!(condition.as_deref(), Some("2"));
            }
            other => panic!("expected Conditional, got {other:?}"),
        }
        // A primary parse that SUCCEEDS is never re-interpreted: a
        // conditional carrying a stray multi-key `value` member keeps
        // its real name/condition.
        let spec: UserConditionSpec = serde_json::from_value(serde_json::json!({
            "name": "weather_mode", "condition": "2", "value": 999,
        }))
        .unwrap();
        match spec {
            UserConditionSpec::Conditional { name, condition } => {
                assert_eq!(name, "weather_mode");
                assert_eq!(condition.as_deref(), Some("2"));
            }
            other => panic!("expected Conditional, got {other:?}"),
        }
        // `user`/`script` in a bound field: multi-key wrappers
        // failure-unwrap after the primary parse fails.
        let bound: UserBoundValue<f64> = serde_json::from_value(serde_json::json!({
            "user": {"value": "opacity", "extra": 1},
            "script": {"value": "opacity()", "extra": 1},
            "value": 0.5,
        }))
        .unwrap();
        match bound {
            UserBoundValue::Bound {
                user,
                script,
                value,
                ..
            } => {
                assert!(matches!(
                    user,
                    Some(UserConditionSpec::PropertyName(ref n)) if n == "opacity"
                ));
                assert_eq!(script.as_deref(), Some("opacity()"));
                assert_eq!(value, 0.5);
            }
            other => panic!("expected Bound, got {other:?}"),
        }
        // The JSON resolve path: a multi-key wrapper around a whole
        // conditional spec failure-unwraps, then the condition
        // evaluates against the user property.
        let mut props = UserPropertyMap::new();
        props.insert("mode".to_string(), serde_json::json!(2));
        let resolved = resolve_json_binding(
            &serde_json::json!({
                "user": {"value": {"name": "mode", "condition": "2"}, "extra": 1},
                "value": false,
            }),
            &props,
        );
        assert_eq!(resolved, serde_json::json!(true));
    }

    #[test]
    fn round49_condition_entry_and_root_multi_key_failure_unwraps() {
        // de_condition: a non-scalar condition without a usable `value`
        // member (multi-element array / empty object / object without
        // `value`) fails the conditional spec instead of degrading to
        // unconditional. (Round-53: SOLE-element arrays now unwrap like
        // every other authored scalar — `[2]`, `{"value":[2],…}` below
        // are good conditions, no longer bad ones.)
        for bad in [
            serde_json::json!([1, 2]),
            serde_json::json!({}),
            serde_json::json!({"mode": "2"}),
            serde_json::json!({"value": {"nested": 1}, "extra": 1}),
        ] {
            let spec = serde_json::from_value::<UserConditionSpec>(serde_json::json!({
                "name": "mode",
                "condition": bad,
            }));
            assert!(spec.is_err(), "condition {bad} must fail the spec");
        }
        // Scalar null stays None (unconditional), absent stays None, and
        // a multi-key wrapper around a scalar still unwraps.
        for (condition, expected) in [
            (serde_json::Value::Null, None),
            (serde_json::json!("2"), Some("2")),
            (serde_json::json!({"value": "2", "extra": 1}), Some("2")),
            // Round-53 sole-array conditions (primary and after the
            // multi-key failure unwrap, composed in either order).
            (serde_json::json!([2]), Some("2")),
            (serde_json::json!([[2]]), Some("2")),
            (serde_json::json!([{"value": "2"}]), Some("2")),
            (serde_json::json!({"value": [2], "extra": 1}), Some("2")),
            (serde_json::json!({"value": ["2"]}), Some("2")),
        ] {
            let spec: UserConditionSpec = serde_json::from_value(serde_json::json!({
                "name": "mode",
                "condition": condition,
            }))
            .unwrap();
            match spec {
                UserConditionSpec::Conditional { condition, .. } => {
                    assert_eq!(condition.as_deref(), expected)
                }
                other => panic!("expected Conditional, got {other:?}"),
            }
        }
        // At the binding level a sole-array condition now APPLIES
        // (mode 3 != "2" → the authored default is not taken)…
        let bound: UserBoundValue<bool> = serde_json::from_value(serde_json::json!({
            "user": {"name": "mode", "condition": [2]},
            "value": true,
        }))
        .unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("mode".to_string(), serde_json::json!(3));
        assert!(!resolve_bound_bool(&bound, &props));
        // …while a still-failing condition (multi-element array) drops
        // the user spec and falls back to the binding default.
        let bound: UserBoundValue<bool> = serde_json::from_value(serde_json::json!({
            "user": {"name": "mode", "condition": [2, 3]},
            "value": true,
        }))
        .unwrap();
        assert!(resolve_bound_bool(&bound, &props));

        // bind_slots entries: a multi-key wrapper entry failure-unwraps
        // BEFORE the index guard, so the real entry's index is judged
        // (and an out-of-range real index still skips the entry).
        let effect = parse_effect_json(
            r#"{"passes":[{"material":"m","bind":[
                {"value":{"name":"g_Texture2","index":2},"extra":1},
                {"value":{"name":"g_Texture3","index":9},"extra":1},
                {"name":"g_Texture1","index":1}
            ]}]}"#,
        )
        .unwrap();
        let binds = &effect.passes[0].bind;
        assert_eq!(binds.len(), 2);
        assert_eq!((binds[0].index, binds[0].name.as_str()), (2, "g_Texture2"));
        assert_eq!(binds[1].index, 1);

        // effects_or_empty / tolerant_list entries: multi-key wrapper
        // entries failure-unwrap to the real entry object (the wrapper
        // would otherwise parse as a placeholder default entry).
        let scene = parse_scene_json(
            r#"{"objects":[{"name":"o","effects":[
                {"value":{"file":"fx.json","name":"fx"},"extra":true}
            ]}]}"#,
        )
        .unwrap();
        assert_eq!(scene.objects[0].effects.len(), 1);
        assert_eq!(scene.objects[0].effects[0].file, "fx.json");
        let effect =
            parse_effect_json(r#"{"passes":[{"value":{"material":"m.json"},"extra":1}]}"#).unwrap();
        assert_eq!(effect.passes.len(), 1);
        assert_eq!(effect.passes[0].material.as_deref(), Some("m.json"));

        // Root multi-key wrapper: from_value_root failure-unwraps to the
        // real scene instead of an all-default SceneFile.
        let scene = parse_scene_json(r#"{"value":{"objects":[{"name":"a"}]},"extra":1}"#).unwrap();
        assert_eq!(scene.objects.len(), 1);
        assert_eq!(scene.objects[0].name, "a");
        // A map root carrying a literal `value` key is data (masking
        // check): the original parse is kept verbatim.
        let map: std::collections::HashMap<String, serde_json::Value> =
            parse_value_first(r#"{"value":123,"other":456}"#).unwrap();
        assert_eq!(map["value"], serde_json::json!(123));
        assert_eq!(map["other"], serde_json::json!(456));

        // Section multi-key wrapper: null_as_default failure-unwraps to
        // the real camera section instead of the default camera.
        let scene =
            parse_scene_json(r#"{"camera":{"value":{"center":"1 2 3"},"extra":1}}"#).unwrap();
        assert_eq!(scene.camera.center, "1 2 3");
    }

    #[test]
    fn round47_multi_key_value_wrappers_failure_unwrap_in_list_fields() {
        // Round-47 slice-86: a multi-key `{"value":[…],"extra":…}`
        // whole-field wrapper is not an array to `unwrap_authored_value`,
        // so it failure-unwraps (like `authored_convertible`) in every
        // list deserializer instead of yielding empty/None.
        let scene =
            parse_scene_json(r#"{"objects":{"value":[{"name":"a"},{"name":"b"}],"extra":1}}"#)
                .unwrap();
        assert_eq!(scene.objects.len(), 2);
        assert_eq!(scene.objects[0].name, "a");
        assert_eq!(scene.objects[1].name, "b");

        let scene = parse_scene_json(
            r#"{"objects":[{"name":"x","effects":{"value":[{"file":"e1"},{"file":"e2"}],"extra":true}}]}"#,
        )
        .unwrap();
        assert_eq!(scene.objects[0].effects.len(), 2);
        assert_eq!(scene.objects[0].effects[0].file, "e1");
        assert_eq!(scene.objects[0].effects[1].file, "e2");

        // bind_slots: whole-field wrapper unwraps; the out-of-range
        // index entry inside is still skipped.
        let effect = parse_effect_json(
            r#"{"passes":[{"material":"m","bind":{"value":[{"name":"g_Texture0","index":0},{"name":"g_Texture1","index":9}],"extra":1}}]}"#,
        )
        .unwrap();
        assert_eq!(effect.passes[0].bind.len(), 1);
        assert_eq!(effect.passes[0].bind[0].index, 0);

        // texture_slots: whole-field wrapper unwraps, and multi-key
        // string entries unwrap their `value` before `as_str` (the
        // null slot keeps its index).
        let material = parse_material_json(
            r#"{"passes":[{"shader":"s","textures":{"value":[{"value":"bg.png","extra":1},null,{"value":"fg.png","x":2}],"extra":9}}]}"#,
        )
        .unwrap();
        assert_eq!(
            material.passes[0].textures,
            vec![Some("bg.png".to_string()), None, Some("fg.png".to_string())]
        );

        // de_sound_list: whole-field + entry multi-key unwraps; the
        // numeric entry stays dropped.
        let scene = parse_scene_json(
            r#"{"objects":[{"name":"x","sound":{"value":[{"value":"a.ogg","extra":1},"b.ogg",42],"extra":2}}]}"#,
        )
        .unwrap();
        assert_eq!(
            scene.objects[0].sound,
            Some(vec!["a.ogg".to_string(), "b.ogg".to_string()])
        );

        // combos_map: multi-key boolean entries failure-unwrap their
        // `value` and map true->1 / false->0 (ints likewise); a
        // non-scalar member still drops only its own entry.
        let scene = parse_scene_json(
            &json!({
                "objects": [{
                    "effects": [{
                        "file": "e",
                        "passes": [{
                            "combos": {
                                "ON": { "value": true, "extra": 1 },
                                "OFF": { "value": false, "extra": 2 },
                                "N": { "value": 3, "extra": 3 },
                                "bad": { "value": [], "extra": 4 }
                            }
                        }]
                    }]
                }]
            })
            .to_string(),
        )
        .unwrap();
        let combos = &scene.objects[0].effects[0].passes[0].combos;
        assert_eq!(combos.get("ON"), Some(&1));
        assert_eq!(combos.get("OFF"), Some(&0));
        assert_eq!(combos.get("N"), Some(&3));
        assert!(!combos.contains_key("bad"));

        // combos_map whole-map wrapper behind the empty-gated
        // fallback: raw entries are not ints, the failure-unwrapped
        // inner map is the real combos map.
        #[derive(serde::Deserialize)]
        struct ComboHolder {
            #[serde(default, deserialize_with = "combos_map")]
            combos: std::collections::HashMap<String, i32>,
        }
        let holder: ComboHolder = serde_json::from_value(json!({
            "combos": { "value": { "WRAPPED": 1 }, "extra": "x" }
        }))
        .unwrap();
        assert_eq!(holder.combos.get("WRAPPED"), Some(&1));
    }

    #[test]
    fn combos_accept_bool_values_as_zero_one() {
        // Bool combo values map 0/1 (renderer parity) instead of
        // dropping the combo entry entirely.
        #[derive(serde::Deserialize)]
        struct ComboHolder {
            #[serde(default, deserialize_with = "combos_map")]
            combos: std::collections::HashMap<String, i32>,
        }
        let holder: ComboHolder = serde_json::from_value(json!({
            "combos": { "on": true, "off": false, "num": 2, "str": "3", "bad": [] }
        }))
        .unwrap();
        assert_eq!(holder.combos.get("on"), Some(&1));
        assert_eq!(holder.combos.get("off"), Some(&0));
        assert_eq!(holder.combos.get("num"), Some(&2));
        assert_eq!(holder.combos.get("str"), Some(&3));
        assert!(!holder.combos.contains_key("bad"));
    }

    #[test]
    fn sole_value_key_maps_are_data_not_wrappers() {
        // A shader constant / combo / instance override literally NAMED
        // "value" (the map's only key) must survive: unwrapping the
        // whole map collapsed it to the inner scalar and lost the entry.
        #[derive(serde::Deserialize)]
        struct MapHolder {
            #[serde(default, deserialize_with = "combos_map")]
            combos: std::collections::HashMap<String, i32>,
            #[serde(default, deserialize_with = "null_as_default")]
            constants: std::collections::HashMap<String, serde_json::Value>,
            #[serde(default, deserialize_with = "opt_value_map")]
            overrides: Option<std::collections::HashMap<String, serde_json::Value>>,
        }
        let holder: MapHolder = serde_json::from_value(json!({
            "combos": { "value": 3 },
            "constants": { "value": 1.5 },
            "overrides": { "value": { "nested": true } }
        }))
        .unwrap();
        assert_eq!(holder.combos.get("value"), Some(&3));
        assert_eq!(holder.constants.get("value"), Some(&json!(1.5)));
        assert_eq!(
            holder.overrides.as_ref().and_then(|m| m.get("value")),
            Some(&json!({ "nested": true }))
        );
        // End-to-end through the real pass struct shape.
        let pass: ScenePassOverride = serde_json::from_value(json!({
            "combos": { "value": 1 },
            "constantshadervalues": { "value": 2.5 }
        }))
        .unwrap();
        assert_eq!(pass.combos.get("value"), Some(&1));
        assert_eq!(
            pass.constantshadervalues["value"].default_value(),
            &json!(2.5)
        );
        let mat_pass: MaterialPassSpec = serde_json::from_value(json!({
            "combos": { "value": 7 },
            "constantshadervalues": { "value": "x" }
        }))
        .unwrap();
        assert_eq!(mat_pass.combos.get("value"), Some(&7));
        assert_eq!(
            mat_pass.constantshadervalues.get("value"),
            Some(&json!("x"))
        );
    }

    #[test]
    fn round54_sole_array_failure_unwrap_map_gate_and_unwrap_fixpoint() {
        // Sole-array of a multi-key failure wrapper inside the root
        // failure candidate: `sole_root_unwrapped` failure-unwraps
        // the sole element to the real document instead of parsing
        // the wrapper as an all-default SceneFile.
        let scene = parse_scene_json(
            r#"{"value":[{"value":{"objects":[{"name":"wrapped"}]},"extra":1}],"extra":2}"#,
        )
        .unwrap();
        assert_eq!(scene.objects.len(), 1);
        assert_eq!(scene.objects[0].name, "wrapped");
        // Same composition at a `null_as_default` section.
        let scene = parse_scene_json(
            r#"{"camera":{"value":[{"value":{"center":"5 5 5"},"extra":1}],"extra":2}}"#,
        )
        .unwrap();
        assert_eq!(scene.camera.center, "5 5 5");

        // Map-target gate: a sole-`{"value": {…}}` data map through
        // `null_as_default` keeps its `value` entry (no binding key),
        // while a binding-shaped wrapper around a map still unwraps.
        #[derive(serde::Deserialize)]
        struct MapHolder {
            #[serde(default, deserialize_with = "null_as_default")]
            constants: std::collections::HashMap<String, serde_json::Value>,
        }
        let holder: MapHolder =
            serde_json::from_value(json!({ "constants": { "value": { "nested": true } } }))
                .unwrap();
        assert_eq!(
            holder.constants.get("value"),
            Some(&json!({ "nested": true })),
            "sole-value data map must survive for map targets"
        );
        let holder: MapHolder =
            serde_json::from_value(json!({ "constants": { "user": "u", "value": { "a": 1 } } }))
                .unwrap();
        assert_eq!(
            holder.constants.get("a"),
            Some(&json!(1)),
            "binding-shaped wrapper around a map still unwraps"
        );
        assert!(!holder.constants.contains_key("value"));

        // Alternating failure/sole chains loop to a fixpoint: one
        // failure+sole pass stops at the inner multi-key object.
        let spec = parse_user_condition_spec(
            json!({ "value": [{ "value": "opacity", "extra": 1 }], "extra": 2 }),
        )
        .expect("alternating chain reaches the spec");
        assert!(matches!(spec, UserConditionSpec::PropertyName(ref s) if s == "opacity"));
        let spec: UserConditionSpec = serde_json::from_value(json!({
            "name": "weather_mode",
            "condition": { "value": [{ "value": "2", "extra": 1 }], "extra": 2 }
        }))
        .unwrap();
        assert!(
            matches!(&spec, UserConditionSpec::Conditional { condition: Some(c), .. } if c == "2")
        );
        let bound: UserBoundValue<String> = serde_json::from_value(json!({
            "script": { "value": [{ "value": "s()", "extra": 1 }], "extra": 2 },
            "value": "fallback"
        }))
        .unwrap();
        assert!(matches!(&bound, UserBoundValue::Bound { script: Some(s), .. } if s == "s()"));
    }

    #[test]
    fn multi_key_failure_unwrap_gated_on_placeholder_and_sole_array_maps() {
        // Root gate: a primary parse with real non-default data (the
        // wrapper's other key is a SceneFile field) is kept verbatim —
        // the `value` member does NOT win.
        let scene = parse_scene_json(
            r#"{"value":{"objects":[{"name":"wrapped"}]},"camera":{"center":"9 9 9"}}"#,
        )
        .unwrap();
        assert_eq!(scene.camera.center, "9 9 9");
        assert!(scene.objects.is_empty(), "non-placeholder primary is data");
        // Section gate: same at `camera` — real `eye` data keeps the
        // primary parse (center stays default, `value` ignored).
        let scene =
            parse_scene_json(r#"{"camera":{"value":{"center":"5 5 5"},"eye":"8 8 8"}}"#).unwrap();
        assert_eq!(scene.camera.eye, "8 8 8");
        assert_eq!(scene.camera.center, "0 0 0");

        // Sole-array whole-map fallback (combos / opt_value_map /
        // scriptproperties): `[{...}]` around the real map unwraps,
        // and a sole-`"value"` data entry inside the array survives.
        #[derive(serde::Deserialize)]
        struct MapHolder {
            #[serde(default, deserialize_with = "combos_map")]
            combos: std::collections::HashMap<String, i32>,
            #[serde(default, deserialize_with = "opt_value_map")]
            overrides: Option<std::collections::HashMap<String, serde_json::Value>>,
        }
        let holder: MapHolder = serde_json::from_value(json!({
            "combos": [{"ON": 1}],
            "overrides": [{"value": {"nested": true}}]
        }))
        .unwrap();
        assert_eq!(holder.combos.get("ON"), Some(&1));
        assert_eq!(
            holder.overrides.as_ref().and_then(|m| m.get("value")),
            Some(&json!({ "nested": true }))
        );
        let holder: MapHolder = serde_json::from_value(json!({
            "combos": [{"value": 3}]
        }))
        .unwrap();
        assert_eq!(holder.combos.get("value"), Some(&3));

        let bound: UserBoundValue<i32> = serde_json::from_value(json!({
            "script": "s()",
            "scriptproperties": [{"prop": 1}],
            "value": 2
        }))
        .unwrap();
        match bound {
            UserBoundValue::Bound {
                scriptproperties,
                value,
                ..
            } => {
                assert_eq!(value, 2);
                assert_eq!(
                    scriptproperties.as_ref().and_then(|m| m.get("prop")),
                    Some(&json!(1))
                );
            }
            UserBoundValue::Plain(_) => panic!("expected binding"),
        }
    }

    #[test]
    fn round55_sole_array_failure_unwrap_placeholder_gated_at_root_and_section() {
        // Root sole-array: a sole element carrying real SceneFile data
        // beside its `value` member is data — the sole-array unwrap
        // yields the element itself (camera kept, `value` ignored),
        // not its failure-unwrapped `value` member.
        let scene = parse_scene_json(
            r#"[{"value":{"objects":[{"name":"wrapped"}]},"camera":{"center":"9 9 9"}}]"#,
        )
        .unwrap();
        assert_eq!(scene.camera.center, "9 9 9");
        assert!(
            scene.objects.is_empty(),
            "non-placeholder sole element is data"
        );
        // Placeholder sole element (no SceneFile fields beside `value`):
        // the failure-unwrap still wins and recovers the wrapped scene.
        let scene =
            parse_scene_json(r#"[{"value":{"objects":[{"name":"wrapped"}]},"extra":1}]"#).unwrap();
        assert_eq!(scene.objects.len(), 1);
        assert_eq!(scene.objects[0].name, "wrapped");
        // Map root in a sole array: a literal `value` entry with a
        // sibling key survives verbatim (no collapse to the member).
        let map: std::collections::HashMap<String, serde_json::Value> =
            parse_value_first(r#"[{"value":{"x":1},"other":2}]"#).unwrap();
        assert_eq!(map["value"], json!({"x": 1}));
        assert_eq!(map["other"], json!(2));
        // Section sole-array (`null_as_default` via `sole_root_unwrapped`):
        // real section data beside `value` keeps the authored section.
        let scene =
            parse_scene_json(r#"{"camera":[{"value":{"center":"5 5 5"},"eye":"8 8 8"}]}"#).unwrap();
        assert_eq!(scene.camera.eye, "8 8 8");
        assert_eq!(scene.camera.center, "0 0 0");
        // Section placeholder sole element still failure-unwraps.
        let scene =
            parse_scene_json(r#"{"camera":[{"value":{"center":"5 5 5"},"extra":1}]}"#).unwrap();
        assert_eq!(scene.camera.center, "5 5 5");
    }

    #[test]
    fn round55_tolerant_list_sole_flatten_placeholder_gated() {
        // A sole element carrying a real entry field (`name`) beside its
        // `value` list is ONE data entry, not a wrapper around the list:
        // the field-level sole-flatten must not discard it.
        let scene =
            parse_scene_json(r#"{"objects":[{"value":[{"name":"wrapped"}],"name":"real"}]}"#)
                .unwrap();
        assert_eq!(scene.objects.len(), 1);
        assert_eq!(scene.objects[0].name, "real");
        // Placeholder sole element (no entry fields beside `value`):
        // the sole-flatten still recovers the wrapped list.
        let scene =
            parse_scene_json(r#"{"objects":[{"value":[{"name":"a"},{"name":"b"}],"extra":1}]}"#)
                .unwrap();
        assert_eq!(scene.objects.len(), 2);
        assert_eq!(scene.objects[0].name, "a");
        assert_eq!(scene.objects[1].name, "b");
    }

    #[test]
    fn unbound_huge_number_bool_field_is_true_not_missing() {
        // The finite guard saturates f32 fields to missing, but a
        // bool-typed field routes a huge (non-zero) number through
        // coerce_bool: Some(true), not None.
        #[derive(serde::Deserialize)]
        struct Holder {
            #[serde(default, deserialize_with = "unbound")]
            flag: Option<bool>,
            #[serde(default, deserialize_with = "unbound")]
            depth: Option<f32>,
        }
        let holder: Holder =
            serde_json::from_value(json!({ "flag": 1e308, "depth": 1e308 })).unwrap();
        assert_eq!(holder.flag, Some(true));
        assert_eq!(holder.depth, None);
        let holder: Holder =
            serde_json::from_value(json!({ "flag": -1e308, "depth": 1.5 })).unwrap();
        assert_eq!(holder.flag, Some(true));
        assert_eq!(holder.depth, Some(1.5));
        // Through the real structs too.
        let general: SceneGeneral =
            serde_json::from_value(json!({ "clearenabled": 1e308 })).unwrap();
        assert_eq!(general.clearenabled, Some(true));
        let model: ModelJsonFile = serde_json::from_value(json!({ "autosize": 1e308 })).unwrap();
        assert_eq!(model.autosize, Some(true));
    }

    #[test]
    fn vector_strings_parse_with_defaults() {
        assert_eq!(
            parse_vec_components("1.00000 -2.5 3e1"),
            vec![1.0, -2.5, 30.0]
        );
        assert_eq!(parse_vec_components(" 1,2 , 3 "), vec![1.0, 2.0, 3.0]);
        assert_eq!(
            parse_vec3_or("960.00000 540.00000 0.00000", Vec3::ZERO),
            Vec3::new(960.0, 540.0, 0.0)
        );
        assert_eq!(
            parse_vec2_or("2560 1440", Vec2::ZERO),
            Vec2::new(2560.0, 1440.0)
        );
        assert_eq!(parse_vec3_or("", Vec3::ONE), Vec3::ONE);
        assert_eq!(parse_vec3_or("2", Vec3::ONE), Vec3::new(2.0, 1.0, 1.0));
        assert_eq!(
            parse_vec4_or("0.5 0.25 1", Vec4::ONE),
            Vec4::new(0.5, 0.25, 1.0, 1.0)
        );
        assert_eq!(parse_vec2_or("1 2 3 4", Vec2::ZERO), Vec2::new(1.0, 2.0));
    }

    #[test]
    fn parses_effect_material_and_model_files() {
        let effect: EffectFile = serde_json::from_value(json!({
            "name": "blur",
            "fbos": [ { "name": "_rt_HalfCompoBuffer1", "scale": 2, "format": "rgba8888" }, { "name": "_rt_Q" } ],
            "passes": [
                { "material": "materials/effects/blur_h.json", "target": "_rt_HalfCompoBuffer1" },
                { "command": "copy", "source": "_rt_HalfCompoBuffer1", "target": "_rt_Q" },
                { "material": "materials/effects/blur_v.json",
                  "bind": [ { "name": "_rt_HalfCompoBuffer1", "index": 0 }, { "name": "_rt_FullFrameBuffer", "index": 1 } ] }
            ]
        }))
        .unwrap();
        assert_eq!(effect.fbos[0].scale, 2);
        assert_eq!(effect.fbos[0].format, "rgba8888");
        assert_eq!(effect.fbos[1].scale, 1);
        assert_eq!(effect.fbos[1].format, "");
        assert_eq!(effect.passes[1].command.as_deref(), Some("copy"));
        assert_eq!(effect.passes[2].bind[1].name, "_rt_FullFrameBuffer");
        assert_eq!(effect.passes[2].bind[1].index, 1);

        let material: MaterialFile = serde_json::from_value(json!({
            "passes": [ { "shader": "genericimage2", "textures": [ "bg", null ], "combos": { "ALPHA": 1 },
                          "constantshadervalues": { "g_Speed": 1.5 } } ]
        }))
        .unwrap();
        let p = &material.passes[0];
        assert_eq!(p.shader, "genericimage2");
        assert_eq!(
            (
                p.blending.as_str(),
                p.depthtest.as_str(),
                p.depthwrite.as_str(),
                p.cullmode.as_str()
            ),
            ("normal", "disabled", "disabled", "nocull")
        );
        assert_eq!(p.textures, vec![Some("bg".to_string()), None]);

        let model: ModelJsonFile = serde_json::from_value(
            json!({ "material": "materials/bg.json", "puppet": "models/bg.mdl", "autosize": true }),
        )
        .unwrap();
        assert_eq!(model.puppet.as_deref(), Some("models/bg.mdl"));
        assert_eq!(model.width, None);
    }

    #[test]
    fn scene_round_trips_through_serde() {
        let scene = parse_scene_json(SCENE).unwrap();
        let text = serde_json::to_string(&scene).unwrap();
        let again = parse_scene_json(&text).unwrap();
        assert_eq!(again.objects.len(), scene.objects.len());
        assert_eq!(
            again.objects[0].alpha.user_property_name(),
            Some("opacity_slider")
        );
    }

    #[test]
    fn condition_matching_handles_bools_numbers_and_strings() {
        use serde_json::json;
        assert!(condition_matches(&json!(true), "1"));
        assert!(condition_matches(&json!(false), "0"));
        assert!(!condition_matches(&json!(false), "1"));
        assert!(condition_matches(&json!(2), "2"));
        assert!(condition_matches(&json!(2.0), "2"));
        assert!(condition_matches(&json!("2"), "2"));
        assert!(!condition_matches(&json!("3"), "2"));
    }

    #[test]
    fn json_bindings_resolve_with_defaults_and_conditions() {
        use serde_json::json;
        let mut props = UserPropertyMap::new();
        assert_eq!(
            resolve_json_binding(&json!({"user": "a", "value": 1}), &props),
            json!(1)
        );
        props.insert("a".into(), json!({"type": "slider", "value": 7}));
        props.insert("m".into(), json!("2"));
        assert_eq!(
            resolve_json_binding(&json!({"user": "a", "value": 1}), &props),
            json!(7)
        );
        let cond = json!({"user": {"name": "m", "condition": "2"}, "value": false});
        assert_eq!(resolve_json_binding(&cond, &props), json!(true));
        // Unusable (array) user value -> binding default, like explicit null.
        props.insert("m".into(), json!(["2"]));
        let cond_default = json!({"user": {"name": "m", "condition": "2"}, "value": true});
        assert_eq!(resolve_json_binding(&cond_default, &props), json!(true));
        // Plain-name (no-condition) bindings apply the same usable-value
        // filter: an array user value, or a value-less project object
        // (returned verbatim by `user_prop_value`'s fallback), must fall
        // back to the authored default instead of passing through.
        props.insert("a".into(), json!([7]));
        assert_eq!(
            resolve_json_binding(&json!({"user": "a", "value": 1}), &props),
            json!(1)
        );
        props.insert("a".into(), json!({"type": "slider"}));
        assert_eq!(
            resolve_json_binding(&json!({"user": "a", "value": 1}), &props),
            json!(1)
        );
        assert_eq!(
            resolve_json_binding(&json!("plain"), &props),
            json!("plain")
        );
        // Doubly-wrapped user values unwrap ALL `value` layers.
        props.insert("a".into(), json!({"value": {"value": 7}}));
        assert_eq!(
            resolve_json_binding(&json!({"user": "a", "value": 1}), &props),
            json!(7)
        );
        // `value`-wrapped nested binding defaults unwrap before the
        // `user` check (missing user falls through the wrapped chain).
        props.insert("b".into(), json!({"value": {"value": 9}}));
        assert_eq!(
            resolve_json_binding(
                &json!({"user": "missing", "value": {"value": {"user": "b", "value": 42}}}),
                &props
            ),
            json!(9)
        );
        assert_eq!(
            resolve_json_binding(
                &json!({"user": "missing", "value": {"value": {"user": "also-missing", "value": 42}}}),
                &props
            ),
            json!(42)
        );
    }

    #[test]
    fn tolerant_ints_reject_out_of_range_and_accept_numeric_strings() {
        // Out-of-range integral floats take the default instead of saturating.
        let effect: EffectFile = serde_json::from_value(json!({
            "passes": [{ "bind": [
                { "name": "ok", "index": 7 },
                { "name": "too-big", "index": 8 },
                { "name": "huge", "index": 1e30 }
            ]}],
            "fbos": [{ "scale": 0 }, { "scale": -3 }, { "scale": 2.0 }, { "scale": "4" }]
        }))
        .unwrap();
        let binds = &effect.passes[0].bind;
        assert_eq!(binds.len(), 1, "binds with index >= 8 are skipped");
        assert_eq!(binds[0].name, "ok");
        assert_eq!(
            effect.fbos[0].scale, 1,
            "zero scale clamps to the minimum of 1"
        );
        assert_eq!(
            effect.fbos[1].scale, 1,
            "negative scale takes the default of 1"
        );
        assert_eq!(effect.fbos[2].scale, 2, "integral float scale accepted");
        assert_eq!(effect.fbos[3].scale, 4, "numeric-string scale accepted");

        #[derive(Deserialize)]
        struct Probe {
            #[serde(default, deserialize_with = "de_i32_zero")]
            n: i32,
            #[serde(default, deserialize_with = "de_usize_zero")]
            u: usize,
        }
        let p: Probe = serde_json::from_value(json!({"n": 1e30, "u": -1.0})).unwrap();
        assert_eq!((p.n, p.u), (0, 0), "out-of-range floats must not saturate");
        let p: Probe = serde_json::from_value(json!({"n": " -12.0 ", "u": "34"})).unwrap();
        assert_eq!((p.n, p.u), (-12, 34));
    }

    #[test]
    fn model_dims_accept_floats_and_strings_but_not_nonpositive() {
        let model: ModelJsonFile =
            serde_json::from_value(json!({"width": 960.0, "height": "540"})).unwrap();
        assert_eq!((model.width, model.height), (Some(960), Some(540)));
        let model: ModelJsonFile =
            serde_json::from_value(json!({"width": -5, "height": 0})).unwrap();
        assert_eq!((model.width, model.height), (None, None));
        let model: ModelJsonFile =
            serde_json::from_value(json!({"width": {"user": "w", "value": "800.0"}})).unwrap();
        assert_eq!(model.width, Some(800));
    }

    #[test]
    fn duplicate_root_keys_are_last_wins() {
        let scene = parse_scene_json(
            r#"{"camera": {"center": "1 1 1"}, "camera": {"center": "2 2 2"}, "objects": []}"#,
        )
        .unwrap();
        assert_eq!(scene.camera.center, "2 2 2");
    }

    #[test]
    fn parse_helpers_strip_leading_bom() {
        let bom = '\u{FEFF}';
        let scene = parse_scene_json(&format!(
            "{bom}{{\"camera\": {{\"center\": \"1 2 3\"}}, \"objects\": []}}"
        ))
        .unwrap();
        assert_eq!(scene.camera.center, "1 2 3");
        let props = parse_user_properties(&format!("{bom}{{\"mode\": 2}}")).unwrap();
        assert_eq!(props["mode"], json!(2));
        assert!(parse_effect_json(&format!("{bom}{{\"passes\": []}}")).is_ok());
        assert!(parse_material_json(&format!("{bom}{{}}")).is_ok());
        assert!(parse_model_json(&format!("{bom}{{}}")).is_ok());
    }

    #[test]
    fn parse_user_properties_duplicate_keys_are_last_wins() {
        let props = parse_user_properties(r#"{"mode": 1, "mode": 2}"#).unwrap();
        assert_eq!(props["mode"], json!(2));
        let props = parse_user_properties(r#"{"mode": 2, "mode": 1}"#).unwrap();
        assert_eq!(props["mode"], json!(1));
    }

    #[test]
    fn value_first_out_of_range_numbers_clamp_instead_of_aborting() {
        // 1e400 overflows f64: serde_json's Value parser rejects it, so the
        // clamp retry must keep the document (and its other fields) alive.
        let scene = parse_scene_json(
            r#"{"objects": [{"name": "x", "alpha": 1e400}], "camera": {"center": "3 4 5"}}"#,
        )
        .unwrap();
        assert_eq!(scene.camera.center, "3 4 5");
        assert_eq!(scene.objects.len(), 1);
        let props = parse_user_properties(r#"{"a": 1e400, "b": -1e400, "c": "1e400"}"#).unwrap();
        assert_eq!(props["c"], json!("1e400"), "string contents stay untouched");
        assert!(props["a"]
            .as_f64()
            .is_some_and(|v| v.is_finite() && v > 0.0));
        assert!(props["b"]
            .as_f64()
            .is_some_and(|v| v.is_finite() && v < 0.0));
    }

    #[test]
    fn round27_value_wrapper_bom_and_salvage_depth_cases() {
        // Single-key `{"value": …}` unwraps before conversion even for
        // T = Value (where conversion alone would keep it verbatim);
        // multi-key objects are legitimately Value-typed and untouched.
        let wrapped = json!({"value": {"value": 42}});
        assert_eq!(
            bound_value_or::<serde_json::Value, _>(&wrapped, || json!("fallback")),
            json!(42)
        );
        assert_eq!(
            authored_convertible::<serde_json::Value>(&json!({"value": [1, 2]}), 0),
            Some(json!([1, 2]))
        );
        let multi = json!({"value": 1, "other": 2});
        assert_eq!(
            bound_value_or::<serde_json::Value, _>(&multi, || json!("fallback")),
            multi
        );
        assert_eq!(
            bound_value_or::<f32, _>(&json!({"value": 2.5}), || 0.0),
            2.5
        );
        // Double BOM strips repeatedly, like the renderer's parse.
        let bom = '\u{FEFF}';
        let scene = parse_scene_json(&format!(
            "{bom}{bom}{{\"camera\": {{\"center\": \"1 2 3\"}}}}"
        ))
        .unwrap();
        assert_eq!(scene.camera.center, "1 2 3");
        // Salvage depth accounting: a legal deep member (assembled
        // depth 127) survives the wrapped probe's extra two levels,
        // while a member at assembled depth 128 is dropped and
        // siblings keep.
        let deep126 = "[".repeat(126) + "1" + &"]".repeat(126);
        let text = format!("{{\"deep\": {deep126}, \"bad\": }}");
        let value = parse_value_first::<serde_json::Value>(&text)
            .expect("127-deep assembled member salvages");
        let expected: serde_json::Value = serde_json::from_str(&deep126).unwrap();
        assert_eq!(value["deep"], expected);
        let deep127 = "[".repeat(127) + "1" + &"]".repeat(127);
        let text = format!("{{\"deep\": {deep127}, \"ok\": 1, \"bad\": }}");
        let value = parse_value_first::<serde_json::Value>(&text)
            .expect("128-deep assembled member drops only");
        assert!(!value.as_object().unwrap().contains_key("deep"));
        assert_eq!(value["ok"], json!(1));
    }

    #[test]
    fn value_first_deep_nesting_drops_only_the_pathological_field() {
        // Nesting past serde_json's recursion cap inside ONE top-level
        // member drops that member (field default); siblings survive.
        let deep = "[".repeat(400) + &"]".repeat(400);
        let text = format!(
            "{{\"camera\": {{\"center\": \"7 8 9\"}}, \"general\": {deep}, \"objects\": []}}"
        );
        let scene = parse_scene_json(&text).unwrap();
        assert_eq!(scene.camera.center, "7 8 9");
        let props = parse_user_properties(&format!("{{\"a\": {deep}, \"b\": 2}}")).unwrap();
        assert_eq!(props["b"], json!(2));
        assert!(!props.contains_key("a"));
    }

    #[test]
    fn fallback_rejects_trailing_garbage_and_decoded_dup_resurrect() {
        let deep = "[".repeat(400) + &"]".repeat(400);
        // Whitespace-only trailing content still salvages in the fallback
        // (a legit trailing newline), garbage does not.
        let props = parse_user_properties(&format!("{{\"a\": {deep}, \"b\": 2}}\n")).unwrap();
        assert_eq!(props["b"], json!(2));
        assert!(parse_user_properties(&format!("{{\"a\": {deep}, \"b\": 2}} garbage")).is_err());
        assert!(
            parse_user_properties(&format!("{{\"a\": {deep}, \"b\": 2}}{{\"c\": 3}}")).is_err()
        );
        // Duplicate accounting by decoded key: the last `"a"` (spelled
        // `"\u0061"`) is pathological and drops; the earlier plain `"a"`
        // must not resurface as the winning value.
        let props = parse_user_properties(&format!("{{\"a\": 1, \"\\u0061\": {deep}}}")).unwrap();
        assert!(
            !props.contains_key("a"),
            "earlier duplicate resurfaced: {props:?}"
        );
        // Unbound finite guard: a clamped out-of-range mintime is missing,
        // not `Some(inf)`; an ordinary value parses.
        let scene = parse_scene_json(
            r#"{"objects":[{"name":"x","mintime":1e400},{"name":"y","mintime":1.5}]}"#,
        )
        .unwrap();
        assert_eq!(scene.objects[0].mintime, None);
        assert_eq!(scene.objects[1].mintime, Some(1.5));
    }

    #[test]
    fn value_first_helpers_last_wins_and_tolerant_lists_keep_indices() {
        // Effect/material/model helpers mirror parse_scene_json: duplicate keys
        // (root and nested) are last-wins instead of aborting the parse.
        let effect = parse_effect_json(
            r#"{"name":"first","name":"second","fbos":[{"scale":999}],"passes":[42,{"material":"m"}]}"#,
        )
        .unwrap();
        assert_eq!(effect.name, "second");
        assert_eq!(effect.fbos[0].scale, 64, "FBO scale capped at 64");
        // Non-object pass entries become placeholder defaults (indices preserved),
        // not dropped.
        assert_eq!(effect.passes.len(), 2);
        assert_eq!(effect.passes[0].material, None);
        assert_eq!(effect.passes[1].material.as_deref(), Some("m"));

        let material =
            parse_material_json(r#"{"passes":[{"shader":"a"},{"shader":"b"}]}"#).unwrap();
        assert_eq!(material.passes.len(), 2);
        assert_eq!(material.passes[1].shader, "b");

        let model = parse_model_json(r#"{"material":"x","material":"y","width":"800.0"}"#).unwrap();
        assert_eq!(model.material, "y");
        assert_eq!(model.width, Some(800));

        // Objects list: a non-object entry keeps its slot as a default object.
        let scene = parse_scene_json(
            r#"{"objects":[{"name":"a"},"junk",{"name":"c","id":"7","parent":2.0,"colorBlendMode":"3"}]}"#,
        )
        .unwrap();
        assert_eq!(scene.objects.len(), 3);
        assert_eq!(scene.objects[0].name, "a");
        assert_eq!(scene.objects[1].name, "");
        assert_eq!(scene.objects[2].name, "c");
        // id/parent/colorBlendMode accept integer floats and numeric strings.
        assert_eq!(scene.objects[2].id, Some(7));
        assert_eq!(scene.objects[2].parent, Some(2));
        assert_eq!(scene.objects[2].color_blend_mode, Some(3));
    }

    #[test]
    fn round33_authored_string_coercion_parity_and_name_unwrap() {
        // Authored defaults use the same numeric-string/bool coercion as
        // the live resolve path: fractional strings for f32 fields and
        // bool words/numbers for bool fields no longer collapse to the
        // field fallback.
        assert_eq!(bound_value_or::<f32, _>(&json!("0.5"), || 1.0), 0.5);
        assert_eq!(bound_value_or::<bool, _>(&json!("false"), || true), false);
        assert_eq!(bound_value_or::<bool, _>(&json!(0), || true), false);
        assert_eq!(bound_value_or::<bool, _>(&json!("1.0"), || false), true);
        assert_eq!(bound_value_or::<bool, _>(&json!("0.0"), || true), false);
        assert_eq!(authored_convertible::<f32>(&json!("0.25"), 0), Some(0.25));
        assert_eq!(authored_convertible::<bool>(&json!("true"), 0), Some(true));
        // coerce_bool accepts float-string forms like condition_matches.
        assert_eq!(coerce_bool(&json!("1.0")), Some(true));
        assert_eq!(coerce_bool(&json!("0.0")), Some(false));
        assert_eq!(coerce_bool(&json!("2")), Some(true));
        assert_eq!(coerce_bool(&json!("inf")), None);
        // Live resolve parity: a bool bound against a "0"/"1.0" user
        // value resolves through the shared coercion, not the default.
        let vis: UserBoundValue<bool> =
            serde_json::from_value(json!({ "user": "flag", "value": true })).unwrap();
        let off = parse_user_properties(r#"{ "flag": "0" }"#).unwrap();
        assert!(!resolve_bound_value(&vis, &off));
        let on = parse_user_properties(r#"{ "flag": "1.0" }"#).unwrap();
        let vis_off: UserBoundValue<bool> =
            serde_json::from_value(json!({ "user": "flag", "value": false })).unwrap();
        assert!(resolve_bound_value(&vis_off, &on));
        // Conditional `name` unwraps a single-key `{"value": …}` wrapper
        // like `condition` does.
        let bound: UserBoundValue<bool> = serde_json::from_value(
            json!({ "user": { "name": { "value": "weather_mode" }, "condition": { "value": "2" } }, "value": true }),
        )
        .unwrap();
        assert_eq!(bound.user_property_name(), Some("weather_mode"));
        let rain = parse_user_properties(r#"{ "weather_mode": 2 }"#).unwrap();
        assert!(resolve_bound_bool(&bound, &rain));
        // Unbound fractional strings (mintime/maxtime shape) and ortho
        // numeric strings convert instead of dropping to the default.
        let scene = parse_scene_json(
            r#"{"objects":[{"name":"x","mintime":"1.5","maxtime":"2.25"}], "general": {"orthogonalprojection": {"width": "2560", "height": "1440", "auto": "true"}}}"#,
        )
        .unwrap();
        assert_eq!(scene.objects[0].mintime, Some(1.5));
        assert_eq!(scene.objects[0].maxtime, Some(2.25));
        assert_eq!(scene.general.orthogonalprojection.width, 2560.0);
        assert_eq!(scene.general.orthogonalprojection.height, 1440.0);
        assert!(scene.general.orthogonalprojection.auto);
        // Bound `visible` authored as a bool string/number default.
        let scene = parse_scene_json(
            r#"{"objects":[{"name":"x","visible":"false"},{"name":"y","visible":0}]}"#,
        )
        .unwrap();
        assert_eq!(scene.objects[0].visible.default_value(), &false);
        assert_eq!(scene.objects[1].visible.default_value(), &false);
        // Nested separator BOM salvage: a FEFF inside the camera object
        // (after `{` and after a comma) keeps the member; a FEFF inside
        // a string value is data and survives untouched.
        let bom = '\u{FEFF}';
        let text = format!(
            "{{\"camera\": {{{bom}\"center\": \"7 8 9\",{bom}\"up\": \"0 1 0\"}}, \"objects\": [{{ \"name\": \"a{bom}b\" }}]}}"
        );
        let scene = parse_scene_json(&text).unwrap();
        assert_eq!(scene.camera.center, "7 8 9");
        assert_eq!(scene.objects[0].name, format!("a{bom}b"));
    }
}
