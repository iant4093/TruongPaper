//! Child particle systems (`children` in a Wallpaper Engine particle file) and the geometry
//! builder that flattens a system and all its children into per-material draw sets.
//!
//! A child system is a separate particle file driven by the parent's particles:
//! - `static`: one instance at a fixed offset from the parent system;
//! - `eventfollow`: one instance per live parent particle, anchored to it (a glow, trail or
//!   body following a single moving emitter particle);
//! - `eventspawn` / `eventdeath`: a short burst where a parent particle spawns / dies.
//!
//! Approximations: a child's `angles` and `probability` are ignored, `scale` is a uniform
//! multiplier on the drawn size, and burst children emit for 0.1 s.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use glam::Vec3;

use crate::particles::{
    ParticleChildKind, ParticleChildSpec, ParticleFile, ParticleOverrides, ParticleSystemInstance,
    SingleParticle, SpriteParticleVertex,
};
use crate::sprite::SpriteSheet;

/// How long a burst (`eventspawn` / `eventdeath`) child keeps emitting, in seconds.
const BURST_SECS: f32 = 0.1;
/// Largest quad count per draw set (16-bit indices, 4 vertices per quad).
const MAX_SET_QUADS: usize = 16_000;

/// Most live child instances in one particle tree (all depths together).
pub(crate) const MAX_TREE_INSTANCES: usize = 2048;
/// Most child instances one `children` entry may hold, whatever its `maxcount` says.
const MAX_GROUP_INSTANCES: usize = 1024;
/// Set when the draw-set quad cap dropped geometry (logged once per process).
static CAP_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Shared counter of free child-instance slots for one particle tree.
pub(crate) fn new_budget() -> Arc<AtomicUsize> {
    Arc::new(AtomicUsize::new(MAX_TREE_INSTANCES))
}

/// Process-wide per-instance seed source: every instance (root or
/// child) draws a distinct seed so simultaneous instances never
/// spawn byte-identical patterns from a shared constant RNG state.
static NEXT_INSTANCE_SEED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn next_instance_seed() -> u64 {
    NEXT_INSTANCE_SEED.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Splitmix64 of an instance seed, as a nonzero spawn-RNG state.
pub(crate) fn seeded_rng_state(instance_seed: u64) -> u64 {
    let mut z = instance_seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    let seeded = z ^ (z >> 31);
    if seeded == 0 {
        0x853C_49E6_748F_EA9B
    } else {
        seeded
    }
}

/// Per-component fallback: a non-finite component keeps `fallback`'s component instead
/// of discarding the whole vector (the old all-or-nothing zeroing teleported anchors).
/// `a + b` per component in f64, saturated to the finite f32 range on
/// cast (NaN stays NaN so `finite_or_per_component` fallbacks still
/// apply): anchor/position sums in f32 overflowed to infinity for
/// huge-but-finite operands whose true sum is representable after
/// saturation, poisoning child anchors.
fn sat_add(a: Vec3, b: Vec3) -> Vec3 {
    let sat = |x: f32, y: f32| -> f32 {
        // Non-finite operands stay non-finite (NaN), so callers'
        // `finite_or_per_component` fallbacks keep their old behaviour;
        // only finite operands saturate at the f32 bounds.
        if !x.is_finite() || !y.is_finite() {
            return f32::NAN;
        }
        let v = x as f64 + y as f64;
        if v.is_nan() {
            f32::NAN
        } else {
            v.clamp(f32::MIN as f64, f32::MAX as f64) as f32
        }
    };
    Vec3::new(sat(a.x, b.x), sat(a.y, b.y), sat(a.z, b.z))
}

fn finite_or_per_component(v: Vec3, fallback: Vec3) -> Vec3 {
    Vec3::new(
        if v.x.is_finite() { v.x } else { fallback.x },
        if v.y.is_finite() { v.y } else { fallback.y },
        if v.z.is_finite() { v.z } else { fallback.z },
    )
}

/// Largest sane child draw scale: beyond this a crafted `scale` is treated as absent
/// and the parent's scale is retained.
const MAX_CHILD_DRAW_SCALE: f32 = 1024.0;
/// Largest sane sprite-sequence multiplier (cycles per lifetime).
const MAX_SEQUENCE_MULTIPLIER: f32 = 1024.0;

/// One prewarm step's particle-step charge for a child of `file` under
/// `overrides` — mirrors `ParticleSystemInstance::max_count` (with the
/// `max(1)` floor `try_charge_prewarm_step` applies), so creation-time
/// budget peeks charge exactly what the first step would.
fn prewarm_step_charge(file: &ParticleFile, overrides: &ParticleOverrides) -> usize {
    let base = file.maxcount.clamp(1, 10_000) as f32;
    ((base * overrides.count.max(0.0)).round().clamp(0.0, base) as usize).max(1)
}

fn sane_draw_scale(v: f32, fallback: f32) -> f32 {
    if v.is_finite() && v > 0.0 && v <= MAX_CHILD_DRAW_SCALE {
        v
    } else {
        fallback
    }
}

/// One taken slot of the tree budget; the slot is returned when the instance is dropped.
struct BudgetSlot(Arc<AtomicUsize>);

impl BudgetSlot {
    fn acquire(budget: &Arc<AtomicUsize>) -> Option<BudgetSlot> {
        budget
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .ok()
            .map(|_| BudgetSlot(budget.clone()))
    }
}

impl Drop for BudgetSlot {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

/// The instances of one entry of a particle file's `children`. The spec is
/// a shared `Arc` (built once per particle file, see
/// `ParticleFile::shared_child_specs`): per-instance groups clone the
/// `Arc`, never the spec's strings.
pub struct ChildGroup {
    spec: Arc<ParticleChildSpec>,
    file: Option<Arc<ParticleFile>>,
    instances: Vec<ChildInstance>,
}

struct ChildInstance {
    /// Id of the followed parent particle (0 for static / burst children).
    parent_id: u64,
    inst: ParticleSystemInstance,
    /// The followed parent particle died: stop emitting and drop once drained.
    orphan: bool,
    _slot: BudgetSlot,
}

/// Recomputes every descendant instance's draw scale from a changed
/// ancestor scale, top-down: each level mirrors `make_child`
/// (`sane(parent * spec.scale.x, parent)`, f32 product), so a subtree
/// whose root draw scale changed through a spec swap keeps its
/// relative sizing instead of staying at birth scales (the child's
/// own spec is unchanged, so its `reconcile_spec` early-return would
/// otherwise never propagate the change to grandchildren).
fn rescale_descendants(groups: &mut [ChildGroup], parent_scale: f32, depth: usize) {
    if depth > 64 {
        return;
    }
    let parent_scale = sane_draw_scale(parent_scale, 1.0);
    for g in groups.iter_mut() {
        for ci in &mut g.instances {
            let prev = ci.inst.draw_scale;
            let next = sane_draw_scale(parent_scale * g.spec.scale.x, parent_scale);
            ci.inst.draw_scale = next;
            if next != prev {
                rescale_descendants(&mut ci.inst.groups, next, depth + 1);
            }
        }
    }
}

impl ChildGroup {
    /// Rebuilds the groups for a swapped-in spec, preserving live
    /// child instances whose child file is unchanged (same `Arc`):
    /// a spec swap must not drop running children (and their tree
    /// budget slots) for entries that did not change, while entries
    /// pointing at a different file start fresh.
    pub(crate) fn reconcile(
        mut old: Vec<ChildGroup>,
        spec: &ParticleFile,
        parent_draw_scale: f32,
    ) -> Vec<ChildGroup> {
        spec.shared_child_specs()
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let file = spec.child_files.get(i).cloned().flatten();
                let instances = match old.get_mut(i) {
                    Some(g)
                        if match (&g.file, &file) {
                            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                            (None, None) => true,
                            _ => false,
                        } =>
                    {
                        let mut instances = std::mem::take(&mut g.instances);
                        if g.spec.kind != c.kind {
                            // Preserving instances across a kind change
                            // strands them: burst/static stepping never
                            // retires a pre-existing instance (a static or
                            // follow instance preserved into a burst keeps
                            // emitting from its stale anchor forever,
                            // holding its budget slot; surplus follow
                            // instances preserved into a static update no
                            // anchor at all). Orphan them instead: they
                            // stop emitting and drain out through the
                            // normal retain, while the new kind spawns
                            // fresh instances under its own rules.
                            for ci in &mut instances {
                                ci.orphan = true;
                                ci.inst.emitting = false;
                            }
                        } else if g.spec.scale.x != c.scale.x {
                            // Same kind, new scale: recompute the preserved
                            // instances' draw scale exactly as `make_child`
                            // would (`sane(parent * new, parent)`, f32
                            // product) from the *actual* parent draw scale
                            // (passed in by the reconciling instance).
                            // Recovering it by inverting the birth scale
                            // (`prev / old_s`) understated the parent
                            // whenever the birth product exceeded the
                            // sane cap and fell back to the parent scale
                            // (prev == parent there, so the ratio read
                            // the parent as ~1). `!=` (not an abs
                            // difference) so a NaN new scale counts as
                            // changed and lands on the make_child
                            // fallback instead of silently keeping the
                            // old multiplier. Changed instances push
                            // the rescale down their own child groups:
                            // their specs are unchanged (their
                            // `reconcile_spec` early-returns), so
                            // grandchildren would otherwise keep birth
                            // scales under a resized parent.
                            let parent_scale = sane_draw_scale(parent_draw_scale, 1.0);
                            for ci in &mut instances {
                                let prev = ci.inst.draw_scale;
                                let next = sane_draw_scale(parent_scale * c.scale.x, parent_scale);
                                ci.inst.draw_scale = next;
                                if next != prev {
                                    rescale_descendants(&mut ci.inst.groups, next, 0);
                                }
                            }
                        }
                        // Trim to the NEW spec's cap: a spec swap that
                        // lowers maxcount preserved every live instance
                        // over the new cap, and creation gates only stop
                        // NEW spawns — the surplus kept stepping and
                        // holding tree budget slots indefinitely (a
                        // static child never drains). Earliest instances
                        // survive (the live static/first follower sits
                        // at the front); dropped slots return via Drop.
                        let cap = (c.maxcount.max(1) as usize).min(MAX_GROUP_INSTANCES);
                        let instances = if instances.len() > cap {
                            // Prefer dropping orphans first: partition so
                            // live followers keep ahead of orphans (both
                            // partitions stay in spawn order), then trim
                            // the tail — orphans drain anyway, and their
                            // budget slots return immediately via Drop.
                            let (live, orphans): (Vec<_>, Vec<_>) =
                                instances.into_iter().partition(|ci| !ci.orphan);
                            let mut instances: Vec<_> = live;
                            instances.extend(orphans);
                            instances.truncate(cap);
                            instances
                        } else {
                            instances
                        };
                        instances
                    }
                    _ => Vec::new(),
                };
                ChildGroup {
                    spec: c.clone(),
                    file,
                    instances,
                }
            })
            .collect()
    }

    pub(crate) fn build(spec: &ParticleFile) -> Vec<ChildGroup> {
        // Shared spec `Arc`s (built once per file) and capped at
        // `MAX_PARTICLE_CHILDREN` (`shared_child_specs`): a huge
        // `children` file must not clone spec strings per instance.
        spec.shared_child_specs()
            .iter()
            .enumerate()
            .map(|(i, c)| ChildGroup {
                spec: c.clone(),
                file: spec.child_files.get(i).cloned().flatten(),
                instances: Vec::new(),
            })
            .collect()
    }
}

impl ParticleSystemInstance {
    fn abs_position(&self, p: &SingleParticle) -> Vec3 {
        if self.worldspace {
            p.position
        } else {
            sat_add(self.anchor, p.position)
        }
    }

    fn make_child(
        &self,
        spec: &ParticleChildSpec,
        file: &Arc<ParticleFile>,
        anchor: Vec3,
        burst: bool,
        cursor: Vec3,
        transition_budget: &mut usize,
    ) -> ParticleSystemInstance {
        self.make_child_with_parent(spec, file, anchor, burst, cursor, transition_budget, None)
    }

    /// [`Self::make_child`] with the parent particle recorded BEFORE
    /// any prewarm spawns, so `inheritinitialvaluefromevent`
    /// initializers copy from it from the first particle.
    #[allow(clippy::too_many_arguments)]
    fn make_child_with_parent(
        &self,
        spec: &ParticleChildSpec,
        file: &Arc<ParticleFile>,
        anchor: Vec3,
        burst: bool,
        cursor: Vec3,
        transition_budget: &mut usize,
        parent: Option<&SingleParticle>,
    ) -> ParticleSystemInstance {
        let mut inst = ParticleSystemInstance::new_unwarmed(Arc::clone(file));
        inst.event_parent = parent.map(|p| Box::new(p.clone()));
        // `new_unwarmed` already draws a distinct seed (shared with
        // root instances); refresh it here so the child's seed is
        // drawn at child-creation time, splitmix-seeded as before.
        inst.instance_seed = next_instance_seed();
        inst.rng_state = seeded_rng_state(inst.instance_seed);
        inst.anchor = finite_or_per_component(anchor, self.anchor);
        let parent_scale = sane_draw_scale(self.draw_scale, 1.0);
        inst.draw_scale = sane_draw_scale(parent_scale * spec.scale.x, parent_scale);
        inst.overrides = self.overrides;
        inst.budget = self.budget.clone();
        // The whole tree shares one live-particle budget.
        inst.particle_budget = self.particle_budget.clone();
        inst.prewarm_budget = self.prewarm_budget.clone();
        if burst {
            inst.emit_until = Some(BURST_SECS);
        } else if self.prewarming || self.prewarm_driven {
            // Created mid-outer-prewarm: do NOT run an independent
            // prewarm loop here. The outer prewarm's chunk steps keep
            // stepping this child (charging each step to the shared
            // budget), so the child ages by exactly the remaining
            // outer warm-up and shares the outer budget — an
            // independent claim + loop at creation double-charged
            // every remaining chunk and double-aged the child by its
            // own starttime on top of the outer one.
        } else {
            // Prewarm at the live cursor (layer space; the child converts
            // by its own anchor in `step_self`), not at `ZERO`, charging
            // the caller's shared transition budget: a fresh budget per
            // child/chunk/nesting level let a mid-step creation spend
            // the per-step periodic-transition cap repeatedly.
            inst.prewarm_with_budget(cursor, transition_budget);
        }
        inst
    }

    /// Spawns, moves and steps the child systems after this system's own step.
    #[allow(dead_code)] // standalone entry kept; tree steps use the budget form
    pub(crate) fn step_children(&mut self, dt: f32, cursor: Vec3) {
        let mut transition_budget = crate::particles::MAX_PERIODIC_TRANSITIONS_PER_STEP;
        self.step_children_with_budget(dt, cursor, &mut transition_budget);
    }

    /// [`Self::step_children`] with the tree step's shared
    /// periodic-transition budget threaded to every child instance.
    pub(crate) fn step_children_with_budget(
        &mut self,
        dt: f32,
        cursor: Vec3,
        transition_budget: &mut usize,
    ) {
        if self.groups.is_empty() {
            // Nobody consumes the events; keep them from accumulating.
            self.spawn_events.clear();
            self.death_events.clear();
            self.spawn_event_parents.clear();
            self.death_event_parents.clear();
            return;
        }
        let spawns = std::mem::take(&mut self.spawn_events);
        let deaths = std::mem::take(&mut self.death_events);
        let spawn_parents = std::mem::take(&mut self.spawn_event_parents);
        let death_parents = std::mem::take(&mut self.death_event_parents);
        let mut groups = std::mem::take(&mut self.groups);
        // Scratch live-parent map shared across EventFollow groups
        // (cleared per group that needs it): building a fresh
        // `HashMap::with_capacity(particles.len())` per group per step
        // reallocated and rehashed the whole particle list for every
        // group, even groups with nothing to follow or spawn.
        // Cloned parent particles (not just positions): follow
        // anchors read `position`, inherit-from-event reads the rest.
        let mut live_parents_scratch: HashMap<u64, SingleParticle> = HashMap::new();
        for g in &mut groups {
            let Some(file) = g.file.clone() else {
                continue;
            };
            let spec = g.spec.clone();
            let cap = (spec.maxcount.max(1) as usize).min(MAX_GROUP_INSTANCES);
            // Prewarm-driven stepping (this system is in its own prewarm loop,
            // or an ancestor's prewarm is stepping this system) charges every
            // child step to the shared prewarm budget (see the stepping loop
            // below). Computed before creation so burst creation can refuse
            // to create instances the exhausted budget could never step.
            let prewarm_context = self.prewarming || self.prewarm_driven;
            match spec.kind {
                ParticleChildKind::Static => {
                    // Orphan/expired parent chain first: when this system was
                    // orphaned (its followed particle died) or its emission
                    // window ended, a static child kept emitting (and
                    // respawning its own static grandchildren) forever,
                    // because nothing ever cleared it. Propagate the stop
                    // down the chain — and check before creating anything:
                    // creating (and prewarming) a child here first meant an
                    // already-orphaned parent still spawned a fresh child
                    // every time its instance list was empty.
                    if !self.emitting {
                        for ci in &mut g.instances {
                            ci.orphan = true;
                            ci.inst.emitting = false;
                        }
                    } else if !g.instances.iter().any(|ci| !ci.orphan) {
                        // Orphans draining beside a fresh static must not
                        // block the gate (`instances.is_empty()` held the
                        // static slot hostage for their whole drain).
                        if let Some(slot) = BudgetSlot::acquire(&self.budget) {
                            let inst = self.make_child(
                                &spec,
                                &file,
                                sat_add(self.anchor, spec.origin),
                                false,
                                cursor,
                                transition_budget,
                            );
                            g.instances.push(ChildInstance {
                                parent_id: 0,
                                inst,
                                orphan: false,
                                _slot: slot,
                            });
                        }
                    }
                    // Anchor follows only the live static instance; an
                    // orphan keeps its birth anchor (overwriting it
                    // teleported the draining particles).
                    if let Some(first) = g.instances.iter_mut().find(|ci| !ci.orphan) {
                        let prev = first.inst.anchor;
                        first.inst.anchor =
                            finite_or_per_component(sat_add(self.anchor, spec.origin), prev);
                    }
                }
                ParticleChildKind::EventFollow => {
                    // Live-parent index built ONCE per gather: the old
                    // per-child binary-search + linear-scan fallback
                    // rescanned the whole particle list for every orphan
                    // (dead parent) on every frame — O(children ×
                    // particles) per step. A dead parent is now a single
                    // map miss (first occurrence wins, matching the old
                    // linear find on an externally reordered list).
                    // Built LAZILY, only when this group has work for
                    // it: existing instances to anchor/orphan-check, or
                    // a free instance slot (and a particle to follow)
                    // for spawning. A group with no instances and no
                    // available slot previously paid a full
                    // O(particles) hash build per group per step for a
                    // map nothing read.
                    let needs_live_parents = !g.instances.is_empty()
                        || (g.instances.len() < cap
                            && !self.particles.is_empty()
                            && self.budget.load(Ordering::Acquire) > 0);
                    if needs_live_parents {
                        live_parents_scratch.clear();
                        let missing = self
                            .particles
                            .len()
                            .saturating_sub(live_parents_scratch.capacity());
                        if missing > 0 {
                            live_parents_scratch.reserve(missing);
                        }
                        for p in &self.particles {
                            live_parents_scratch
                                .entry(p.id)
                                .or_insert_with(|| p.clone());
                        }
                    }
                    let live_parents = &live_parents_scratch;
                    for ci in &mut g.instances {
                        match live_parents.get(&ci.parent_id) {
                            Some(parent) => {
                                // Refresh the event parent every step
                                // (running-value inherit reads it, and
                                // newborn particles inherit from it).
                                ci.inst.event_parent = Some(Box::new(parent.clone()));
                                let parent_pos = parent.position;
                                let pos = if self.worldspace {
                                    parent_pos
                                } else {
                                    sat_add(self.anchor, parent_pos)
                                };
                                let prev = ci.inst.anchor;
                                ci.inst.anchor =
                                    finite_or_per_component(sat_add(pos, spec.origin), prev);
                            }
                            None => {
                                ci.orphan = true;
                                ci.inst.emitting = false;
                            }
                        }
                    }
                    let mut followed: HashSet<u64> =
                        g.instances.iter().map(|c| c.parent_id).collect();
                    for p in &self.particles {
                        if g.instances.len() >= cap {
                            break;
                        }
                        if followed.contains(&p.id) {
                            continue;
                        }
                        let Some(slot) = BudgetSlot::acquire(&self.budget) else {
                            break;
                        };
                        let pos = sat_add(self.abs_position(p), spec.origin);
                        let inst = self.make_child_with_parent(
                            &spec,
                            &file,
                            pos,
                            false,
                            cursor,
                            transition_budget,
                            Some(p),
                        );
                        g.instances.push(ChildInstance {
                            parent_id: p.id,
                            inst,
                            orphan: false,
                            _slot: slot,
                        });
                        // Record the just-created follow in the same loop:
                        // a duplicate particle id later in the list must
                        // not spawn a second follower for the same parent.
                        followed.insert(p.id);
                    }
                }
                ParticleChildKind::EventSpawn | ParticleChildKind::EventDeath => {
                    let (events, parents) = if spec.kind == ParticleChildKind::EventSpawn {
                        (&spawns, &spawn_parents)
                    } else {
                        (&deaths, &death_parents)
                    };
                    for (pos, parent) in events.iter().zip(parents.iter()) {
                        if g.instances.len() >= cap {
                            break;
                        }
                        // During prewarm, a burst created after the shared
                        // prewarm budget ran out could never be stepped
                        // (charge-fail skipped it): it neither emitted nor
                        // drained, held its slot, and fired with every other
                        // stale burst after prewarm ended. Skip creation
                        // entirely when one step no longer fits the budget.
                        if prewarm_context
                            && self.prewarm_budget.load(Ordering::Acquire)
                                < prewarm_step_charge(&file, &self.overrides)
                        {
                            break;
                        }
                        let Some(slot) = BudgetSlot::acquire(&self.budget) else {
                            break;
                        };
                        let inst = self.make_child_with_parent(
                            &spec,
                            &file,
                            sat_add(*pos, spec.origin),
                            true,
                            cursor,
                            transition_budget,
                            Some(parent),
                        );
                        g.instances.push(ChildInstance {
                            parent_id: 0,
                            inst,
                            orphan: false,
                            _slot: slot,
                        });
                    }
                }
            }
            let overrides = self.overrides;
            // Prewarm-driven stepping charges every child step to the shared
            // prewarm budget (`prewarm_context`, computed above). Without the
            // charge, an ancestor's ~200 prewarm steps each stepped the whole
            // subtree for free on top of every child's own prewarm claim.
            for ci in &mut g.instances {
                ci.inst.overrides = overrides;
                if prewarm_context {
                    if !ci.inst.try_charge_prewarm_step() {
                        // Burst children that can no longer be stepped in
                        // prewarm must not linger unstepped (created this
                        // frame, or missed by the creation peek when earlier
                        // instances consumed the last charge): mark them dead
                        // so the retain below drains fresh ones immediately
                        // and frees their slots instead of firing stale.
                        if matches!(
                            spec.kind,
                            ParticleChildKind::EventSpawn | ParticleChildKind::EventDeath
                        ) {
                            ci.orphan = true;
                            ci.inst.emitting = false;
                        }
                        continue;
                    }
                    ci.inst.prewarm_driven = true;
                    ci.inst.step_inner(dt, cursor, transition_budget);
                    ci.inst.prewarm_driven = false;
                } else {
                    ci.inst.step_inner(dt, cursor, transition_budget);
                }
            }
            g.instances
                .retain(|ci| !((ci.orphan || !ci.inst.emitting) && ci.inst.is_drained()));
        }
        self.groups = groups;
    }

    /// No live particles and no live child instances.
    fn is_drained(&self) -> bool {
        self.particles.is_empty() && self.groups.iter().all(|g| g.instances.is_empty())
    }

    /// Appends this system's geometry, and its children's, to the matching sets of `out`.
    ///
    /// `sheets` holds the sprite-sheet of each plan entry's texture, if animated.
    pub fn gather_geometry(
        &self,
        plan: &[DrawSetPlan],
        sheets: &[Option<Arc<SpriteSheet>>],
        out: &mut [SetGeometry],
    ) {
        // Index the plan by (rope, material) once per top-level call
        // (one plan version): the linear scan string-compared the
        // material for every instance every frame (2048 instances ×
        // 4096 plan entries), while the lookup is now O(1). First
        // entry wins on duplicate keys, matching `position` semantics.
        let mut index: std::collections::HashMap<(bool, &str), usize> =
            std::collections::HashMap::new();
        for (i, s) in plan.iter().enumerate() {
            index.entry((s.rope, s.material.as_str())).or_insert(i);
        }
        self.gather_geometry_indexed(&index, sheets, out);
    }

    fn gather_geometry_indexed(
        &self,
        index: &std::collections::HashMap<(bool, &str), usize>,
        sheets: &[Option<Arc<SpriteSheet>>],
        out: &mut [SetGeometry],
    ) {
        if let Some(rope) = draw_kind(&self.spec) {
            let material = self.spec.material.as_str();
            if let Some(&i) = index.get(&(rope, material)) {
                if let Some(geo) = out.get_mut(i) {
                    if rope {
                        self.push_rope(geo);
                    } else {
                        self.push_sprites(geo, sheets.get(i).and_then(|s| s.as_deref()));
                    }
                }
            }
        }
        for g in &self.groups {
            // Live followers first, draining orphans after them: the
            // draw-set capacity is a hard tail truncation (`fit`), so
            // orphans appended in birth order sat ahead of the newest
            // live followers and the live geometry was cut while stale
            // orphans kept their slots. Appending orphans last makes
            // `fit` truncate orphans first.
            for ci in g.instances.iter().filter(|ci| !ci.orphan) {
                ci.inst.gather_geometry_indexed(index, sheets, out);
            }
            for ci in g.instances.iter().filter(|ci| ci.orphan) {
                ci.inst.gather_geometry_indexed(index, sheets, out);
            }
        }
    }

    fn push_sprites(&self, geo: &mut SetGeometry, sheet: Option<&SpriteSheet>) {
        const UVS: [[f32; 2]; 4] = [[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]];
        for p in &self.particles {
            if !p.alive {
                continue;
            }
            // Externally pushed particles never went through the
            // post-step finite filter: a non-finite age/lifetime
            // poisons `norm_age` (and non-finite velocity/rotation/
            // color/alpha poison the vertex fields below) — drop
            // the particle instead of emitting a poisoned vertex.
            if !p.age.is_finite()
                || !p.lifetime.is_finite()
                || !p.velocity.is_finite()
                || !p.rotation.is_finite()
                || !p.color.is_finite()
                || !p.alpha.is_finite()
            {
                continue;
            }
            if geo.vertices.len() + 4 > u16::MAX as usize {
                break;
            }
            // Size computed in f64 and saturated to the finite f32 range; a
            // non-finite product (NaN inputs) drops the particle instead of
            // emitting a poisoned vertex.
            let half_size = p.size as f64 * 0.5 * self.draw_scale as f64;
            if half_size.is_nan() {
                continue;
            }
            let half_size = half_size.clamp(f32::MIN as f64, f32::MAX as f64) as f32;
            let base = geo.vertices.len() as u16;
            let pos = self.abs_position(p).to_array();
            // Anchor+position overflowed to inf/NaN (huge anchors): drop the
            // particle instead of emitting poisoned vertices.
            if !pos.iter().all(|v| v.is_finite()) {
                continue;
            }
            let norm_age = ((p.age / p.lifetime.max(0.0001) as f64).clamp(0.0, 1.0)) as f32;
            if !norm_age.is_finite() {
                continue;
            }
            // Sprite sheets play through their frames `sequencemultiplier` times per lifetime.
            let frame = sheet.map(|s| {
                let n = s.frame_count().max(1);
                if self.spec.random_frame {
                    (
                        random_frame_index(
                            p.id ^ self.instance_seed.wrapping_mul(0x2545_f491_4f6c_dd1d),
                            n,
                        ),
                        s,
                    )
                } else {
                    // Finite-but-astronomical multipliers overflow `norm_age * seq` to
                    // inf/NaN; clamp to a sane range (negative counts as absent).
                    let seq = if self.spec.sequence_multiplier.is_finite()
                        && self.spec.sequence_multiplier >= 0.0
                    {
                        self.spec.sequence_multiplier.min(MAX_SEQUENCE_MULTIPLIER)
                    } else {
                        1.0
                    };
                    let t = (norm_age * seq).rem_euclid(1.0);
                    (((t * n as f32) as usize).min(n - 1), s)
                }
            });
            for uv in UVS {
                let corner = uv;
                let uv = match frame {
                    Some((idx, s)) => s.map_uv(idx, uv),
                    None => uv,
                };
                geo.vertices.push(SpriteParticleVertex {
                    position: pos,
                    texcoord_rot_size: [corner[0], corner[1], p.rotation.z, half_size],
                    color: [p.color.x, p.color.y, p.color.z, p.alpha],
                    velocity_life: [p.velocity.x, p.velocity.y, p.velocity.z, norm_age],
                    rotation_xy: uv,
                });
            }
            if !geo.skip_sprite_indices {
                geo.indices.extend_from_slice(&[
                    base,
                    base + 1,
                    base + 2,
                    base,
                    base + 2,
                    base + 3,
                ]);
            }
        }
    }

    /// A ribbon through the particles in spawn order, as quads with the corner baked into the
    /// vertex position (the sprite shader adds a zero-size offset). `v` runs along the rope.
    fn push_rope(&self, geo: &mut SetGeometry) {
        let n = self.particles.len();
        if n < 2 {
            return;
        }
        let pt = |i: usize| self.abs_position(&self.particles[i]);
        let first = geo.vertices.len();
        for (i, p) in self.particles.iter().enumerate() {
            if !p.alive {
                continue;
            }
            // Mirror `push_sprites`: externally pushed particles never
            // went through the post-step finite filter — non-finite
            // age/lifetime/velocity/rotation/color/alpha would poison
            // the emitted vertex fields, so drop the rope point.
            if !p.age.is_finite()
                || !p.lifetime.is_finite()
                || !p.velocity.is_finite()
                || !p.rotation.is_finite()
                || !p.color.is_finite()
                || !p.alpha.is_finite()
            {
                continue;
            }
            if geo.vertices.len() + 2 > u16::MAX as usize {
                break;
            }
            let prev = pt(i.saturating_sub(1));
            let next = pt((i + 1).min(n - 1));
            // Direction normalised in f64: the f32 difference of huge
            // opposite endpoints overflows to infinity and normalised to
            // zero (dropping the rope direction) even though the true
            // direction is perfectly representable.
            let dir = {
                let dx = next.x as f64 - prev.x as f64;
                let dy = next.y as f64 - prev.y as f64;
                let len = dx.hypot(dy);
                if len.is_finite() && len > 0.0 {
                    Vec3::new((dx / len) as f32, (dy / len) as f32, 0.0)
                } else {
                    Vec3::ZERO
                }
            };
            let normal = Vec3::new(-dir.y, dir.x, 0.0);
            // Saturated in f64 like the sprite path; NaN drops this rope point.
            let half_f64 = p.size as f64 * 0.5 * self.draw_scale as f64;
            if half_f64.is_nan() {
                continue;
            }
            let half = half_f64.clamp(f32::MIN as f64, f32::MAX as f64) as f32;
            // Corners saturate in f64 (`sat_add`): a huge particle at a
            // huge position overflowed f32 to infinity and the point was
            // dropped, where the true corner saturates to the f32 bound.
            // Non-finite inputs still yield NaN corners via `sat_add`,
            // and those points drop rather than poisoning the vertex
            // buffer (an index gap would follow, so skip both corners).
            let offset = normal * half;
            let corner_a = sat_add(pt(i), offset);
            let corner_b = sat_add(pt(i), -offset);
            if !corner_a.is_finite() || !corner_b.is_finite() {
                continue;
            }
            let v = i as f32 / (n - 1) as f32;
            let norm_age = ((p.age / p.lifetime.max(0.0001) as f64).clamp(0.0, 1.0)) as f32;
            if !norm_age.is_finite() {
                continue;
            }
            for (corner, u) in [(corner_a, 0.0f32), (corner_b, 1.0)] {
                geo.vertices.push(SpriteParticleVertex {
                    position: corner.to_array(),
                    texcoord_rot_size: [u, v, 0.0, 0.0],
                    color: [p.color.x, p.color.y, p.color.z, p.alpha],
                    velocity_life: [p.velocity.x, p.velocity.y, p.velocity.z, norm_age],
                    rotation_xy: [u, v],
                });
            }
        }
        let written = (geo.vertices.len() - first) / 2;
        let start = first as u16;
        for i in 0..written.saturating_sub(1) {
            let a = start + (2 * i) as u16;
            geo.indices
                .extend_from_slice(&[a, a + 1, a + 3, a, a + 3, a + 2]);
        }
    }
}

/// `Some(true)` for a rope renderer, `Some(false)` for sprites, `None` when the file draws
/// nothing itself (no renderer, only children).
pub fn draw_kind(file: &ParticleFile) -> Option<bool> {
    match file.renderer.first() {
        Some(r) => {
            let name = r.name.trim();
            Some(name.eq_ignore_ascii_case("rope") || name.eq_ignore_ascii_case("ropetrail"))
        }
        // Stock presets without renderer and without children keep drawing as sprites.
        None if file.children.is_empty() => Some(false),
        None => None,
    }
}

/// One GPU draw set: all systems sharing a material and renderer kind.
#[derive(Debug, Clone, PartialEq)]
pub struct DrawSetPlan {
    pub material: String,
    pub rope: bool,
    /// Upper bound of quads drawn at once.
    pub capacity: usize,
}

/// Vertices and indices for one draw set, built each frame.
#[derive(Debug, Default, Clone)]
pub struct SetGeometry {
    pub vertices: Vec<SpriteParticleVertex>,
    pub indices: Vec<u16>,
    /// The caller draws sprites with a fixed quad index pattern, so `push_sprites` leaves
    /// `indices` empty.
    pub skip_sprite_indices: bool,
}

impl SetGeometry {
    /// Cuts the geometry to at most `capacity` quads, keeping only whole triangles whose
    /// vertices survive.
    pub fn fit(&mut self, capacity: usize) {
        // Checked products: a huge capacity wrapped `capacity * 4` to a
        // small truncate length (or panicked in debug builds).
        let vert_cap = capacity.checked_mul(4).unwrap_or(usize::MAX);
        let index_cap = capacity.checked_mul(6).unwrap_or(usize::MAX);
        if (self.vertices.len() > vert_cap || self.indices.len() > index_cap)
            && !CAP_LOGGED.swap(true, Ordering::Relaxed)
        {
            tracing::warn!("particle draw set exceeds {capacity} quads; extra particles dropped");
        }
        self.vertices.truncate(vert_cap);
        self.indices.truncate(index_cap);
        let n = self.vertices.len();
        let keep = self
            .indices
            .chunks_exact(6)
            .take_while(|c| c.iter().all(|&i| (i as usize) < n))
            .count();
        self.indices.truncate(keep * 6);
    }
}

/// Lists the draw sets of a system tree in draw order (parent first, then children in file
/// order), merging systems with the same material and renderer kind.
pub fn plan_draw_sets(root: &ParticleFile) -> Vec<DrawSetPlan> {
    let mut out = Vec::new();
    let mut visits = MAX_PLAN_VISITS;
    plan_rec(root, 1, &mut out, &mut visits);
    for s in &mut out {
        s.capacity = s.capacity.clamp(1, MAX_SET_QUADS);
    }
    out
}

/// Systems visited when planning one tree. Real trees have a handful; a file listing itself as
/// a child many times would otherwise be walked (children ^ depth) times.
const MAX_PLAN_VISITS: usize = 4096;

fn plan_rec(file: &ParticleFile, instances: usize, out: &mut Vec<DrawSetPlan>, visits: &mut usize) {
    if *visits == 0 {
        return;
    }
    *visits -= 1;
    if let Some(rope) = draw_kind(file) {
        let quads = instances.saturating_mul(file.maxcount.clamp(1, 10_000) as usize);
        match out
            .iter_mut()
            .find(|s| s.rope == rope && s.material == file.material)
        {
            Some(s) => s.capacity = s.capacity.saturating_add(quads),
            None => out.push(DrawSetPlan {
                material: file.material.clone(),
                rope,
                capacity: quads,
            }),
        }
    }
    for (i, c) in file.children.iter().enumerate() {
        let Some(Some(child)) = file.child_files.get(i) else {
            continue;
        };
        let n = match c.kind {
            ParticleChildKind::Static => instances,
            // Burst children accumulate instances from spawn/death events over their
            // whole burst lifetime, which can far exceed the live-parent count the
            // bound below assumes — bound by the per-group instance cap that
            // `step_children` actually enforces instead, so the draw-set capacity
            // covers live burst geometry (the MAX_SET_QUADS clamp still bounds it;
            // anything past that is dropped deterministically by `SetGeometry::fit`).
            // EventFollow groups accumulate the same way: drained orphans
            // hold group slots alongside live followers up to the same
            // per-group cap, so bounding by live parents alone under-sized
            // the draw set and `fit` cut live followers (orphans gathered
            // first). Bound by the group cap here as well.
            ParticleChildKind::EventSpawn
            | ParticleChildKind::EventDeath
            | ParticleChildKind::EventFollow => (c.maxcount.max(1) as usize)
                .min(MAX_GROUP_INSTANCES)
                .saturating_mul(instances),
        };
        plan_rec(child, n, out, visits);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> ParticleFile {
        ParticleFile::from_json_str(s).unwrap()
    }

    fn tree() -> ParticleFile {
        let mut root = parse(
            r#"{"maxcount":1,"renderer":[],
                "emitter":[{"name":"sphererandom","rate":100,"distancemin":0,"distancemax":0}],
                "initializer":[{"name":"lifetimerandom","min":100,"max":100}],
                "children":[
                  {"name":"c/body.json","type":"eventfollow","maxcount":4},
                  {"name":"c/trail.json","type":"eventfollow","maxcount":4}]}"#,
        );
        let read = |p: &str| -> Option<String> {
            match p {
                "c/body.json" => Some(
                    r#"{"maxcount":1,"material":"m/body.json","renderer":[{"name":"sprite"}],
                        "emitter":[{"name":"sphererandom","rate":1000,"distancemin":0,"distancemax":0}],
                        "initializer":[{"name":"lifetimerandom","min":1,"max":1},
                                       {"name":"sizerandom","min":10,"max":10}]}"#
                        .into(),
                ),
                "c/trail.json" => Some(
                    r#"{"maxcount":100,"flags":1,"material":"m/trail.json","renderer":[{"name":"rope"}],
                        "emitter":[{"name":"sphererandom","rate":50,"distancemin":0,"distancemax":0}],
                        "initializer":[{"name":"lifetimerandom","min":2,"max":2},
                                       {"name":"sizerandom","min":6,"max":6},
                                       {"name":"velocityrandom","min":"10 0 0","max":"10 0 0"}],
                        "operator":[{"name":"movement"}]}"#
                        .into(),
                ),
                _ => None,
            }
        };
        root.resolve_children(&read);
        root
    }

    #[test]
    fn planning_a_wide_self_similar_tree_stays_bounded() {
        // 200 children per level, 4 levels: 1.6e9 visits without the cap.
        let children = (0..200)
            .map(|_| r#"{"name":"c.json","maxcount":10000}"#)
            .collect::<Vec<_>>()
            .join(",");
        let level = |child: Option<std::sync::Arc<ParticleFile>>| {
            let mut f = parse(&format!(
                r#"{{"maxcount":10000,"material":"m.json","children":[{children}]}}"#
            ));
            f.child_files = vec![child; f.children.len()];
            std::sync::Arc::new(f)
        };
        let mut file = level(None);
        for _ in 0..4 {
            file = level(Some(file));
        }
        let started = std::time::Instant::now();
        let plan = plan_draw_sets(&file);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(plan.iter().all(|s| s.capacity <= MAX_SET_QUADS));
    }

    #[test]
    fn parses_child_specs() {
        let f = parse(
            r#"{"children":[{"name":"a.json","type":"static","origin":"60 0 0","scale":"2 2 2","maxcount":3},
                            {"name":"b.json"}]}"#,
        );
        assert_eq!(f.children.len(), 2);
        assert_eq!(f.children[0].kind, ParticleChildKind::Static);
        assert_eq!(f.children[0].origin, Vec3::new(60.0, 0.0, 0.0));
        assert_eq!(f.children[0].scale, Vec3::splat(2.0));
        assert_eq!(f.children[0].maxcount, 3);
        // An omitted `type` is WE's default kind: a single static instance.
        assert_eq!(f.children[1].kind, ParticleChildKind::Static);
        assert_eq!(f.children[1].maxcount, 10);
    }

    #[test]
    fn plan_lists_children_in_order_without_parent_set() {
        let plan = plan_draw_sets(&tree());
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].material, "m/body.json");
        assert!(!plan[0].rope);
        assert!(plan[1].rope);
        // Round 29: EventFollow draw sets are bounded by the per-group
        // instance cap (trail group maxcount 4 × 1 parent instance ×
        // the trail file's 100 rope quads), not by the live-parent
        // count, so draining orphans beside live followers still fit.
        assert_eq!(plan[1].capacity, 400);
    }

    #[test]
    fn round29_live_followers_gather_before_orphans_for_fit() {
        // Orphans accumulated in birth order sat ahead of live
        // followers, so `fit` truncation kept stale orphans and cut
        // the newest live geometry. Live instances now gather first.
        let mut sys = ParticleSystemInstance::new(tree());
        for _ in 0..10 {
            sys.step(0.05, Vec3::ZERO);
        }
        assert!(!sys.groups[0].instances.is_empty());
        let spec = sys.groups[0].spec.clone();
        let file = sys.groups[0].file.clone().expect("body file");
        sys.groups[0].instances[0].orphan = true;
        sys.groups[0].instances[0].inst.anchor = Vec3::new(9999.0, 0.0, 0.0);
        let slot = BudgetSlot::acquire(&sys.budget).expect("tree budget slot");
        let mut child_budget = crate::particles::MAX_PERIODIC_TRANSITIONS_PER_STEP;
        let mut live = sys.make_child(
            &spec,
            &file,
            Vec3::new(5555.0, 0.0, 0.0),
            false,
            Vec3::ZERO,
            &mut child_budget,
        );
        for _ in 0..10 {
            live.step(0.05, Vec3::ZERO);
        }
        live.anchor = Vec3::new(5555.0, 0.0, 0.0);
        assert!(!live.particles.is_empty(), "live follower spawned");
        sys.groups[0].instances.push(ChildInstance {
            parent_id: 999_999,
            inst: live,
            orphan: false,
            _slot: slot,
        });
        let plan = plan_draw_sets(&sys.spec);
        let mut out = vec![SetGeometry::default(); plan.len()];
        sys.gather_geometry(&plan, &[], &mut out);
        out[0].fit(1);
        assert_eq!(out[0].vertices.len(), 4, "one quad kept");
        let x = out[0].vertices[0].position[0];
        assert!((x - 5555.0).abs() < 200.0, "live quad first, x={x}");
    }

    #[test]
    fn follow_children_track_the_parent_particle_and_trail_stays_in_world() {
        let mut sys = ParticleSystemInstance::new(tree());
        let plan = plan_draw_sets(&sys.spec);
        for _ in 0..30 {
            sys.step(0.05, Vec3::ZERO);
            // Move the only parent particle 100 units per second to the right.
            for p in &mut sys.particles {
                p.position.x += 5.0;
            }
        }
        let mut out = vec![SetGeometry::default(); plan.len()];
        sys.gather_geometry(&plan, &[], &mut out);
        // Body sprite: 4 vertices, centred on the parent particle.
        assert_eq!(out[0].vertices.len(), 4);
        let parent_x = sys.particles[0].position.x;
        assert!((out[0].vertices[0].position[0] - parent_x).abs() < 6.0);
        // Rope: several points left behind, so its x range is wide, and 2 vertices per point.
        let xs: Vec<f32> = out[1].vertices.iter().map(|v| v.position[0]).collect();
        assert!(out[1].vertices.len() >= 6);
        let span = xs.iter().cloned().fold(f32::MIN, f32::max)
            - xs.iter().cloned().fold(f32::MAX, f32::min);
        assert!(span > 20.0, "span {span}");
        assert_eq!(out[1].indices.len() % 6, 0);
        let n = out[1].vertices.len();
        assert!(out[1].indices.iter().all(|&i| (i as usize) < n));
    }

    #[test]
    fn static_child_is_offset_and_scaled() {
        let mut root = parse(
            r#"{"maxcount":1,"children":[{"name":"s.json","type":"static","origin":"60 0 0","scale":"2 2 2"}]}"#,
        );
        root.resolve_children(&|p| {
            (p == "s.json").then(|| {
                r#"{"maxcount":1,"material":"m","renderer":[{"name":"sprite"}],
                    "emitter":[{"name":"sphererandom","rate":100,"distancemin":0,"distancemax":0}],
                    "initializer":[{"name":"lifetimerandom","min":5,"max":5},
                                   {"name":"sizerandom","min":10,"max":10}]}"#
                    .to_string()
            })
        });
        let plan = plan_draw_sets(&root);
        let mut sys = ParticleSystemInstance::new(root);
        sys.step(0.1, Vec3::ZERO);
        let mut out = vec![SetGeometry::default(); plan.len()];
        sys.gather_geometry(&plan, &[], &mut out);
        assert_eq!(out[0].vertices.len(), 4);
        assert!((out[0].vertices[0].position[0] - 60.0).abs() < 1e-3);
        // size 10 -> half 5, doubled by the child's scale.
        assert!((out[0].vertices[0].texcoord_rot_size[3] - 10.0).abs() < 1e-3);
    }

    #[test]
    fn burst_children_end_and_are_dropped() {
        let mut root = parse(
            r#"{"maxcount":2,"emitter":[{"name":"sphererandom","rate":10,"distancemin":0,"distancemax":0}],
                "initializer":[{"name":"lifetimerandom","min":0.2,"max":0.2}],
                "children":[{"name":"d.json","type":"eventdeath","maxcount":50}]}"#,
        );
        root.resolve_children(&|p| {
            (p == "d.json").then(|| {
                r#"{"maxcount":5,"material":"m","renderer":[{"name":"sprite"}],
                    "emitter":[{"name":"sphererandom","rate":100,"distancemin":0,"distancemax":0}],
                    "initializer":[{"name":"lifetimerandom","min":0.1,"max":0.1}]}"#
                    .to_string()
            })
        });
        let mut sys = ParticleSystemInstance::new(root);
        let mut max_instances = 0;
        for _ in 0..200 {
            sys.step(0.05, Vec3::ZERO);
            max_instances = max_instances.max(sys.groups[0].instances.len());
        }
        assert!(max_instances > 0);
        assert!(max_instances <= 50);
        // Parent keeps spawning, so some instances are alive but none stay past their burst.
        assert!(sys.groups[0]
            .instances
            .iter()
            .all(|ci| ci.inst.emitting || !ci.inst.particles.is_empty()));
    }

    #[test]
    fn skipped_sprite_indices_leave_the_index_list_empty_but_keep_vertices() {
        let mut sys = ParticleSystemInstance::new(tree());
        let plan = plan_draw_sets(&sys.spec);
        for _ in 0..30 {
            sys.step(0.05, Vec3::ZERO);
        }
        let mut full = vec![SetGeometry::default(); plan.len()];
        sys.gather_geometry(&plan, &[], &mut full);
        let mut skip: Vec<SetGeometry> = plan
            .iter()
            .map(|e| SetGeometry {
                skip_sprite_indices: !e.rope,
                ..SetGeometry::default()
            })
            .collect();
        sys.gather_geometry(&plan, &[], &mut skip);
        assert_eq!(full[0].vertices.len(), skip[0].vertices.len());
        assert!(!full[0].indices.is_empty());
        assert!(skip[0].indices.is_empty());
        // Ropes keep their indices.
        assert_eq!(full[1].indices, skip[1].indices);
    }

    #[test]
    fn fit_drops_triangles_with_missing_vertices() {
        let v = SpriteParticleVertex {
            position: [0.0; 3],
            texcoord_rot_size: [0.0; 4],
            color: [1.0; 4],
            velocity_life: [0.0; 4],
            rotation_xy: [0.0; 2],
        };
        let mut g = SetGeometry {
            vertices: vec![v; 6],
            indices: vec![0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7],
            ..SetGeometry::default()
        };
        g.fit(10);
        assert_eq!(g.indices.len(), 6);
    }

    #[test]
    fn renderless_leaf_still_draws_as_sprites() {
        let f = parse(r#"{"maxcount":3,"material":"m"}"#);
        assert_eq!(draw_kind(&f), Some(false));
        let f = parse(r#"{"children":[{"name":"x"}]}"#);
        assert_eq!(draw_kind(&f), None);
        // Case-insensitive renderer names classify without allocating
        // a lowercased copy per call.
        let f = parse(r#"{"renderer":[{"name":"ROPE"}]}"#);
        assert_eq!(draw_kind(&f), Some(true));
        let f = parse(r#"{"renderer":[{"name":"RopeTrail"}]}"#);
        assert_eq!(draw_kind(&f), Some(true));
        let f = parse(r#"{"renderer":[{"name":"sprite"}]}"#);
        assert_eq!(draw_kind(&f), Some(false));
    }

    #[test]
    fn sprite_sheet_frame_follows_particle_age() {
        use truongpaper_we_formats::TexFrameInfo;
        let frame = |x: f32| TexFrameInfo {
            image_id: 0,
            frametime: 1.0,
            x,
            y: 0.0,
            width: 32.0,
            width_y: 0.0,
            height_x: 0.0,
            height: 64.0,
        };
        let sheet = Arc::new(SpriteSheet::new(&[frame(0.0), frame(32.0)], 64, 64).unwrap());
        let root = parse(
            r#"{"maxcount":1,"material":"m","renderer":[{"name":"sprite"}],
                "emitter":[{"name":"sphererandom","rate":100,"distancemin":0,"distancemax":0}],
                "initializer":[{"name":"lifetimerandom","min":10,"max":10}]}"#,
        );
        let plan = plan_draw_sets(&root);
        let mut sys = ParticleSystemInstance::new(root);
        let sheets = [Some(sheet)];
        let max_u = |sys: &ParticleSystemInstance| {
            let mut out = vec![SetGeometry::default(); 1];
            sys.gather_geometry(&plan, &sheets, &mut out);
            out[0]
                .vertices
                .iter()
                .map(|v| v.rotation_xy[0])
                .fold(0.0f32, f32::max)
        };
        sys.step(0.1, Vec3::ZERO);
        // First half of the lifetime: frame 0 covers u in 0..0.5.
        assert!((max_u(&sys) - 0.5).abs() < 1e-4);
        sys.step(6.0, Vec3::ZERO);
        sys.particles[0].age = 6.0;
        // Second half: frame 1 covers u in 0.5..1.
        assert!((max_u(&sys) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn hostile_maxcount_is_capped_and_budgeted() {
        let mut root = parse(
            r#"{"maxcount":10000,"renderer":[],
                "emitter":[{"name":"sphererandom","rate":200000,"distancemin":0,"distancemax":0}],
                "initializer":[{"name":"lifetimerandom","min":100,"max":100}],
                "children":[
                  {"name":"c/a.json","type":"eventfollow","maxcount":4000000000},
                  {"name":"c/a.json","type":"eventfollow","maxcount":4000000000},
                  {"name":"c/a.json","type":"eventfollow","maxcount":4000000000}]}"#,
        );
        root.resolve_children(&|_: &str| {
            Some(
                r#"{"maxcount":4,"material":"m/a.json","renderer":[{"name":"sprite"}],
                    "emitter":[{"name":"sphererandom","rate":10,"distancemin":0,"distancemax":0}],
                    "initializer":[{"name":"lifetimerandom","min":1,"max":1}]}"#
                    .into(),
            )
        });
        let mut sys = ParticleSystemInstance::new(root);
        for _ in 0..3 {
            sys.step(0.05, Vec3::ZERO);
        }
        assert!(sys.particles.len() > 3000);
        let live: usize = sys.groups.iter().map(|g| g.instances.len()).sum();
        assert!(live <= MAX_TREE_INSTANCES, "{live} instances");
        assert!(sys
            .groups
            .iter()
            .all(|g| g.instances.len() <= MAX_GROUP_INSTANCES));
        let taken = MAX_TREE_INSTANCES - sys.budget.load(Ordering::Acquire);
        assert_eq!(taken, live);
        // Dropping the tree returns every slot.
        let budget = sys.budget.clone();
        drop(sys);
        assert_eq!(budget.load(Ordering::Acquire), MAX_TREE_INSTANCES);
    }

    #[test]
    fn round20_tree_particle_budget_caps_total_live_particles() {
        // Per-instance maxcount (10k) x instances was unbounded across the
        // tree; the shared live-particle budget caps the total.
        let mut root = parse(
            r#"{"maxcount":10000,"renderer":[],
                "emitter":[{"name":"sphererandom","rate":200000,"distancemin":0,"distancemax":0}],
                "initializer":[{"name":"lifetimerandom","min":100,"max":100}],
                "children":[
                  {"name":"c/a.json","type":"eventfollow","maxcount":10000}]}"#,
        );
        root.resolve_children(&|_: &str| {
            Some(
                r#"{"maxcount":10000,"material":"m/a.json","renderer":[{"name":"sprite"}],
                    "emitter":[{"name":"sphererandom","rate":200000,"distancemin":0,"distancemax":0}],
                    "initializer":[{"name":"lifetimerandom","min":100,"max":100}]}"#
                    .into(),
            )
        });
        let mut sys = ParticleSystemInstance::new(root);
        let budget = Arc::new(AtomicUsize::new(5_000));
        sys.particle_budget = budget.clone();
        for _ in 0..3 {
            sys.step(0.05, Vec3::ZERO);
        }
        fn count_live(sys: &ParticleSystemInstance) -> usize {
            sys.particles.len()
                + sys
                    .groups
                    .iter()
                    .flat_map(|g| g.instances.iter().map(|ci| count_live(&ci.inst)))
                    .sum::<usize>()
        }
        let total = count_live(&sys);
        assert!(total <= 5_000, "{total} live particles over tree budget");
        assert!(total > 0);
        drop(sys);
        assert_eq!(
            budget.load(Ordering::Acquire),
            5_000,
            "slots returned on drop"
        );
    }

    #[test]
    fn round20_children_capped_and_specs_shared_across_instances() {
        let many: Vec<String> = (0..200)
            .map(|_| r#"{"name":"c.json"}"#.to_string())
            .collect();
        let file = parse(&format!(
            r#"{{"maxcount":1,"children":[{}]}}"#,
            many.join(",")
        ));
        assert_eq!(
            file.children.len(),
            crate::particles::MAX_PARTICLE_CHILDREN,
            "children list capped at parse"
        );
        let arc = Arc::new(file);
        let a = ParticleSystemInstance::new_unwarmed(arc.clone());
        let b = ParticleSystemInstance::new_unwarmed(arc.clone());
        assert_eq!(a.groups.len(), crate::particles::MAX_PARTICLE_CHILDREN);
        assert!(
            Arc::ptr_eq(&a.groups[0].spec, &b.groups[0].spec),
            "spec Arc shared"
        );
        assert!(Arc::ptr_eq(&a.groups[0].spec, &arc.shared_child_specs()[0]));
    }

    #[test]
    fn round20_orphan_static_does_not_block_gate_or_teleport() {
        let mut root = parse(
            r#"{"maxcount":1,"children":[{"name":"s.json","type":"static","origin":"60 0 0"}]}"#,
        );
        root.resolve_children(&|p| {
            (p == "s.json").then(|| {
                r#"{"maxcount":1,"material":"m","renderer":[{"name":"sprite"}],
                    "emitter":[{"name":"sphererandom","rate":100,"distancemin":0,"distancemax":0}],
                    "initializer":[{"name":"lifetimerandom","min":100,"max":100}]}"#
                    .to_string()
            })
        });
        let mut sys = ParticleSystemInstance::new(root);
        sys.step(0.05, Vec3::ZERO);
        assert_eq!(sys.groups[0].instances.len(), 1);
        sys.groups[0].instances[0].orphan = true;
        sys.groups[0].instances[0].inst.emitting = false;
        sys.groups[0].instances[0].inst.anchor = Vec3::new(999.0, 0.0, 0.0);
        sys.step(0.05, Vec3::ZERO);
        let orphan = &sys.groups[0].instances[0];
        assert!(orphan.orphan);
        assert_eq!(
            orphan.inst.anchor,
            Vec3::new(999.0, 0.0, 0.0),
            "orphan anchor untouched"
        );
        assert!(
            sys.groups[0].instances.iter().any(|ci| !ci.orphan),
            "fresh static created despite draining orphan"
        );
    }

    #[test]
    fn round20_child_cursor_linked_points_land_on_cursor_not_anchor() {
        let mut root = parse(
            r#"{"maxcount":1,"children":[{"name":"s.json","type":"static","origin":"60 0 0"}]}"#,
        );
        root.resolve_children(&|p| {
            (p == "s.json").then(|| {
                r#"{"maxcount":10,"material":"m","renderer":[{"name":"sprite"}],"starttime":1,
                    "emitter":[{"name":"sphererandom","rate":100,"distancemin":0,"distancemax":0,"controlpoint":0}],
                    "controlpoint":[{"id":0,"flags":1,"offset":"0 0 0"}],
                    "initializer":[{"name":"lifetimerandom","min":100,"max":100},
                                   {"name":"sizerandom","min":10,"max":10}]}"#
                    .to_string()
            })
        });
        let plan = plan_draw_sets(&root);
        let mut sys = ParticleSystemInstance::new(root);
        sys.step(0.05, Vec3::new(100.0, 0.0, 0.0));
        let mut out = vec![SetGeometry::default(); plan.len()];
        sys.gather_geometry(&plan, &[], &mut out);
        assert!(!out[0].vertices.is_empty());
        for v in &out[0].vertices {
            assert!(
                (v.position[0] - 100.0).abs() < 1e-3,
                "child particle at cursor x=100, got {}",
                v.position[0]
            );
        }
    }

    #[test]
    fn leaf_systems_do_not_accumulate_events() {
        let root = parse(
            r#"{"maxcount":50,"renderer":[],
                "emitter":[{"name":"sphererandom","rate":200,"distancemin":0,"distancemax":0}],
                "initializer":[{"name":"lifetimerandom","min":0.1,"max":0.1}]}"#,
        );
        let mut sys = ParticleSystemInstance::new(root);
        for _ in 0..100 {
            sys.step(0.05, Vec3::ZERO);
            sys.step_children(0.05, Vec3::ZERO);
        }
        assert!(sys.spawn_events.is_empty());
        assert!(sys.death_events.is_empty());
    }

    #[test]
    fn non_finite_particles_are_killed() {
        let root = parse(
            r#"{"maxcount":10,"renderer":[],
                "emitter":[{"name":"sphererandom","rate":100,"distancemin":0,"distancemax":0}],
                "initializer":[{"name":"lifetimerandom","min":100,"max":100}]}"#,
        );
        let mut sys = ParticleSystemInstance::new(root);
        sys.step(0.05, Vec3::ZERO);
        assert!(!sys.particles.is_empty());
        sys.particles[0].position.x = f32::NAN;
        sys.step(0.01, Vec3::ZERO);
        assert!(sys.particles.iter().all(|p| p.position.is_finite()));
    }
    #[test]
    fn non_finite_child_scale_keeps_parent_draw_scale() {
        let mut root = parse(
            r#"{"maxcount":1,"children":[{"name":"s.json","type":"static","scale":"2 2 2"}]}"#,
        );
        root.resolve_children(&|p| {
            (p == "s.json")
                .then(|| r#"{"maxcount":1,"operator":[{"name":"movement"}]}"#.to_string())
        });
        root.children[0].scale.x = f32::NAN;
        root.children[0].origin = Vec3::splat(f32::INFINITY);
        let mut sys = ParticleSystemInstance::new(root);
        sys.step(0.05, Vec3::ZERO);
        let child = &sys.groups[0].instances[0].inst;
        assert_eq!(child.draw_scale, 1.0);
        assert_eq!(child.anchor, Vec3::ZERO);
    }

    #[test]
    fn round19_reconcile_orphans_kind_changes_and_rescales_same_kind() {
        let child_json = r#"{"maxcount":1,"operator":[{"name":"movement"}]}"#;
        let make_instance = |file: &Arc<ParticleFile>, draw_scale: f32| {
            let mut inst = ParticleSystemInstance::new_unwarmed(file.clone());
            inst.draw_scale = draw_scale;
            ChildInstance {
                parent_id: 0,
                inst,
                orphan: false,
                _slot: BudgetSlot::acquire(&new_budget()).expect("budget slot"),
            }
        };
        // Kind change (static -> eventspawn) on the same child file Arc:
        // the preserved instance is orphaned and stopped, not left to
        // emit from its stale anchor under burst rules forever.
        let file: Arc<ParticleFile> = Arc::new(parse(child_json));
        let mut old_spec = parse(child_json);
        old_spec.children = vec![ParticleChildSpec {
            name: "s.json".into(),
            kind: ParticleChildKind::Static,
            origin: Vec3::ZERO,
            scale: Vec3::splat(2.0),
            angles: Vec3::ZERO,
            maxcount: 10,
            probability: 1.0,
        }];
        let old_group = ChildGroup {
            spec: Arc::new(old_spec.children[0].clone()),
            file: Some(file.clone()),
            instances: vec![make_instance(&file, 2.0)],
        };
        let mut new_spec = parse(child_json);
        new_spec.children = vec![ParticleChildSpec {
            kind: ParticleChildKind::EventSpawn,
            ..old_spec.children[0].clone()
        }];
        new_spec.child_files = vec![Some(file.clone())];
        let groups = ChildGroup::reconcile(vec![old_group], &new_spec, 1.0);
        assert_eq!(groups[0].instances.len(), 1);
        assert!(
            groups[0].instances[0].orphan,
            "kind-mismatched instance orphaned"
        );
        assert!(!groups[0].instances[0].inst.emitting);
        // Scale-only change on the same kind refreshes the preserved
        // instance's draw scale through the spec ratio (2 -> 3).
        let old_group = ChildGroup {
            spec: Arc::new(ParticleChildSpec {
                kind: ParticleChildKind::Static,
                ..old_spec.children[0].clone()
            }),
            file: Some(file.clone()),
            instances: vec![make_instance(&file, 2.0)],
        };
        let mut new_spec = parse(child_json);
        new_spec.children = vec![ParticleChildSpec {
            scale: Vec3::splat(3.0),
            ..old_spec.children[0].clone()
        }];
        new_spec.child_files = vec![Some(file.clone())];
        let groups = ChildGroup::reconcile(vec![old_group], &new_spec, 1.0);
        assert!(!groups[0].instances[0].orphan);
        assert_eq!(groups[0].instances[0].inst.draw_scale, 3.0);
        // NaN new scale counts as changed and lands on the make_child
        // fallback (parent-relative scale = prev / old = 2 / 2 = 1),
        // not the stale multiplier.
        let old_group = ChildGroup {
            spec: Arc::new(old_spec.children[0].clone()),
            file: Some(file.clone()),
            instances: vec![make_instance(&file, 2.0)],
        };
        let mut new_spec = parse(child_json);
        new_spec.children = vec![ParticleChildSpec {
            scale: Vec3::splat(f32::NAN),
            ..old_spec.children[0].clone()
        }];
        new_spec.child_files = vec![Some(file.clone())];
        let groups = ChildGroup::reconcile(vec![old_group], &new_spec, 1.0);
        assert_eq!(groups[0].instances[0].inst.draw_scale, 1.0);
        // Ratio product past the sane cap falls back to the
        // parent-relative scale (parent 50), not to prev.
        let old_group = ChildGroup {
            spec: Arc::new(old_spec.children[0].clone()),
            file: Some(file.clone()),
            instances: vec![make_instance(&file, 100.0)],
        };
        let mut new_spec = parse(child_json);
        new_spec.children = vec![ParticleChildSpec {
            scale: Vec3::splat(100.0),
            ..old_spec.children[0].clone()
        }];
        new_spec.child_files = vec![Some(file.clone())];
        let groups = ChildGroup::reconcile(vec![old_group], &new_spec, 50.0);
        assert_eq!(groups[0].instances[0].inst.draw_scale, 50.0);
    }

    #[test]
    fn round21_rescale_uses_actual_parent_scale_and_propagates_to_grandchildren() {
        let child_json = r#"{"maxcount":1,"operator":[{"name":"movement"}]}"#;
        let make_instance = |file: &Arc<ParticleFile>, draw_scale: f32| {
            let mut inst = ParticleSystemInstance::new_unwarmed(file.clone());
            inst.draw_scale = draw_scale;
            ChildInstance {
                parent_id: 0,
                inst,
                orphan: false,
                _slot: BudgetSlot::acquire(&new_budget()).expect("budget slot"),
            }
        };
        let file: Arc<ParticleFile> = Arc::new(parse(child_json));
        let child_spec = |scale: f32| ParticleChildSpec {
            name: "s.json".into(),
            kind: ParticleChildKind::Static,
            origin: Vec3::ZERO,
            scale: Vec3::splat(scale),
            angles: Vec3::ZERO,
            maxcount: 10,
            probability: 1.0,
        };
        // Fallback-born child: parent 100 × old scale 100 exceeded the
        // sane cap, so birth left draw_scale == parent (100). The old
        // ratio inversion read the parent as 100/100 = 1; the actual
        // parent scale gives sane(100 × 2) = 200 for the new scale.
        let old_group = ChildGroup {
            spec: Arc::new(child_spec(100.0)),
            file: Some(file.clone()),
            instances: vec![make_instance(&file, 100.0)],
        };
        let mut new_spec = parse(child_json);
        new_spec.children = vec![child_spec(2.0)];
        new_spec.child_files = vec![Some(file.clone())];
        let groups = ChildGroup::reconcile(vec![old_group], &new_spec, 100.0);
        assert_eq!(groups[0].instances[0].inst.draw_scale, 200.0);
        // Grandchild propagation: parent 2, child scale 2 -> 5 rewrites
        // the child 4 -> 10; the grandchild (scale 3, birth 12 under
        // the old child scale) follows to 30 even though its own spec
        // and the child's spec arc are unchanged.
        let mut child_inst = make_instance(&file, 4.0);
        child_inst.inst.groups = vec![ChildGroup {
            spec: Arc::new(child_spec(3.0)),
            file: Some(file.clone()),
            instances: vec![make_instance(&file, 12.0)],
        }];
        let old_group = ChildGroup {
            spec: Arc::new(child_spec(2.0)),
            file: Some(file.clone()),
            instances: vec![child_inst],
        };
        let mut new_spec = parse(child_json);
        new_spec.children = vec![child_spec(5.0)];
        new_spec.child_files = vec![Some(file.clone())];
        let groups = ChildGroup::reconcile(vec![old_group], &new_spec, 2.0);
        let child = &groups[0].instances[0].inst;
        assert_eq!(child.draw_scale, 10.0);
        assert_eq!(child.groups[0].instances[0].inst.draw_scale, 30.0);
    }

    #[test]
    fn child_instances_share_the_parsed_file() {
        let mut root = parse(r#"{"maxcount":1,"children":[{"name":"s.json","type":"static"}]}"#);
        root.resolve_children(&|p| {
            (p == "s.json")
                .then(|| r#"{"maxcount":1,"operator":[{"name":"movement"}]}"#.to_string())
        });
        let mut sys = ParticleSystemInstance::new(root);
        sys.step(0.05, Vec3::ZERO);
        let file = sys.groups[0].file.clone().unwrap();
        let child = &sys.groups[0].instances[0].inst;
        assert!(Arc::ptr_eq(&child.spec, &file));
    }

    #[test]
    fn round14_rope_corners_saturate_instead_of_dropping_the_point() {
        // Two huge particles diagonal from each other with huge sizes:
        // the f32 corner sum overflowed to infinity and dropped the
        // point; saturated f64 corners stay finite (at the f32 bound).
        let spec = parse(
            r#"{"maxcount":10,"flags":1,"material":"m/trail.json","renderer":[{"name":"rope"}],
                "emitter":[{"name":"sphererandom","rate":0,"distancemin":0,"distancemax":0}]}"#,
        );
        let mut sys = ParticleSystemInstance::new_unwarmed(std::sync::Arc::new(spec));
        let particle = |position: Vec3, id: u64| SingleParticle {
            position,
            initial_position: position,
            velocity: Vec3::ZERO,
            rotation: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            color: Vec3::ONE,
            initial_color: Vec3::ONE,
            alpha: 1.0,
            initial_alpha: 1.0,
            size: 3e38,
            initial_size: 3e38,
            oscillate_base_alpha: 1.0,
            oscillate_base_size: 3e38,
            age: 0.0,
            lifetime: 1.0,
            noise_seed: 0.0,
            alive: true,
            id,
        };
        sys.particles.push(particle(Vec3::new(3e38, 0.0, 0.0), 1));
        sys.particles.push(particle(Vec3::new(0.0, 3e38, 0.0), 2));
        let mut geo = SetGeometry::default();
        sys.push_rope(&mut geo);
        assert_eq!(geo.vertices.len(), 4, "both rope points survive");
        assert!(
            geo.vertices
                .iter()
                .all(|v| v.position.iter().all(|c| c.is_finite())),
            "{:?}",
            geo.vertices
        );
    }

    #[test]
    fn round22_child_instances_get_distinct_rng_states() {
        // Simultaneous burst/follow children must not spawn from the
        // same constant RNG state (byte-identical patterns).
        let parent = ParticleSystemInstance::new_unwarmed(Arc::new(tree()));
        let file = Arc::new(parse(r#"{"maxcount":1}"#));
        let spec = ParticleChildSpec {
            name: "x.json".into(),
            kind: ParticleChildKind::EventSpawn,
            origin: Vec3::ZERO,
            scale: Vec3::ONE,
            angles: Vec3::ZERO,
            maxcount: 1,
            probability: 1.0,
        };
        let mut budget = crate::particles::MAX_PERIODIC_TRANSITIONS_PER_STEP;
        let a = parent.make_child(&spec, &file, Vec3::ZERO, true, Vec3::ZERO, &mut budget);
        let b = parent.make_child(&spec, &file, Vec3::ZERO, true, Vec3::ZERO, &mut budget);
        assert_ne!(a.instance_seed, b.instance_seed);
        assert_ne!(a.rng_state, b.rng_state);
        assert_ne!(a.rng_state, 0x853C_49E6_748F_EA9B);
    }
}

/// A stable pseudo-random sheet frame for particle `id` (`animationmode: "randomframe"`).
fn random_frame_index(id: u64, frames: usize) -> usize {
    let mut x = id.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x % frames.max(1) as u64) as usize
}

#[cfg(test)]
mod random_frame_tests {
    use super::random_frame_index;

    #[test]
    fn random_frames_are_stable_in_range_and_spread() {
        let picks: Vec<usize> = (0..64).map(|id| random_frame_index(id, 8)).collect();
        assert!(picks.iter().all(|&f| f < 8));
        assert_eq!(random_frame_index(5, 8), random_frame_index(5, 8));
        let mut seen = [false; 8];
        for f in picks {
            seen[f] = true;
        }
        assert!(seen.iter().filter(|s| **s).count() >= 6);
        assert_eq!(random_frame_index(3, 1), 0);
    }

    #[test]
    fn instance_seed_changes_the_frame_for_the_same_id() {
        let mix = |seed: u64| 1u64 ^ seed.wrapping_mul(0x2545_f491_4f6c_dd1d);
        let picks: std::collections::HashSet<usize> =
            (1..40).map(|s| random_frame_index(mix(s), 8)).collect();
        assert!(picks.len() >= 5);
    }
}
