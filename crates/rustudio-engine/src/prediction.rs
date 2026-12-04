//! `RunService:GetPredictionStatus` / `SetPredictionMode` under Server
//! Authority.
//!
//! Measured in Studio 0.749: the status is per
//! instance, not per assembly. On the client an instance is Predicted when
//! a script set its mode On (and not Off), or when it is the root part of a
//! predicted assembly, that root's parent Model, or the Humanoid in that
//! Model. Other parts of a predicted assembly (the Head, the non-root part
//! of a welded pair), anchored parts, folders, the Workspace, Terrain and
//! parts the client made itself are None. Predicted assemblies: the local
//! character's, those holding an instance set On, and the unanchored ones
//! within a radius of the character that grows from 0 at spawn by
//! `mech::SA_PREDICTION_RADIUS_GROWTH` studs a second (measured in Studio 0.749) up to
//! `mech::SA_PREDICTION_RADIUS_MAX` (estimate). The server answers
//! Authoritative for every instance (estimate: Studio answered None for a
//! just-created unanchored part, Authoritative for an anchored one).
//!
//! Worked out when a script asks: nothing is computed per
//! frame, and the physics world (busy in its job during the frame) is not
//! needed: the client's own document has the assemblies and positions.

use std::collections::HashSet;

use rbx_dom_weak::types::{Ref, Variant};
use rustudio_core::doc;
use rustudio_core::mech;

use crate::runtime::domains::world::part::with_graph;
use crate::runtime::{world, Side, World};

/// Enum.PredictionStatus values.
pub const AUTHORITATIVE: u32 = 0;
pub const PREDICTED: u32 = 1;
pub const NONE: u32 = 2;

/// What the client predicts (`World.predicted`).
#[derive(Default, Debug)]
pub struct Predicted {
    /// SetPredictionMode On / Off (Automatic takes an instance out of both).
    pub on: HashSet<Ref>,
    pub off: HashSet<Ref>,
    /// The local character's HumanoidRootPart (client ref) and the side's
    /// `World::time` when it spawned (Play sets it).
    pub character: Option<(Ref, f64)>,
    /// Instances this client's scripts made (never predicted on their own).
    pub client_made: HashSet<Ref>,
}

impl Predicted {
    /// SetPredictionMode (Enum.PredictionMode Automatic 0, On 1, Off 2).
    pub fn set_mode(&mut self, r: Ref, mode: u32) {
        self.on.remove(&r);
        self.off.remove(&r);
        match mode {
            1 => {
                self.on.insert(r);
            }
            2 => {
                self.off.insert(r);
            }
            _ => {}
        }
    }
}

/// The automatic prediction radius `t` seconds after the character spawned.
pub fn radius(t: f64) -> f32 {
    (t.max(0.0) as f32 * mech::SA_PREDICTION_RADIUS_GROWTH).min(mech::SA_PREDICTION_RADIUS_MAX)
}

/// `RunService:GetPredictionStatus(r)` on this side.
pub fn status(lua: &mlua::Lua, r: Ref) -> mlua::Result<u32> {
    let w = world(lua)?;
    if w.side == Side::Server {
        return Ok(AUTHORITATIVE);
    }
    if !w.authority.server {
        return Ok(NONE);
    }
    Ok(client_status(&w, r))
}

fn client_status(w: &World, r: Ref) -> u32 {
    let p = &w.predicted;
    if p.off.contains(&r) {
        return NONE;
    }
    if p.on.contains(&r) {
        return PREDICTED;
    }
    let d = w.d();
    let Some(class) = d.class_of(r) else { return NONE };
    let predicted = if doc::is_a(class.as_str(), "BasePart") {
        root_predicted(w, r)
    } else if class == "Model" {
        model_predicted(w, r)
    } else if class == "Humanoid" {
        let parent = d.dom.get_by_ref(r).map(|i| i.parent()).unwrap_or_else(Ref::none);
        d.class_of(parent).is_some_and(|c| c == "Model") && model_predicted(w, parent)
    } else {
        false
    };
    if predicted { PREDICTED } else { NONE }
}

/// A Model whose direct child is the root part of a predicted assembly.
fn model_predicted(w: &World, m: Ref) -> bool {
    let d = w.d();
    let Some(i) = d.dom.get_by_ref(m) else { return false };
    i.children()
        .iter()
        .any(|c| d.class_of(*c).is_some_and(|k| doc::is_a(k.as_str(), "BasePart")) && root_predicted(w, *c))
}

/// Whether `r` is the root part of an assembly this client predicts.
fn root_predicted(w: &World, r: Ref) -> bool {
    let d = w.d();
    let p = &w.predicted;
    if p.off.contains(&r) || p.client_made.contains(&r) {
        return false;
    }
    let Some(ws) = d.workspace() else { return false };
    if !d.is_ancestor(ws, r) {
        return false;
    }
    let (root, grounded, members) = with_graph(d, |g| (g.root(d, r), g.grounded(d, r), g.assembly(g.root(d, r))));
    if root != r || grounded {
        return false;
    }
    let Some((hrp, spawned)) = p.character else { return false };
    // (The character's own assembly. Seated in a car the assembly's root is
    // the car's: Studio 0.749 answered None for a chassis with the predicted
    // character seated on it; its HumanoidRootPart stays
    // Predicted through the PlayerModule's SetPredictionMode On.)
    if r == hrp {
        return true;
    }
    if members.iter().any(|m| p.on.contains(m)) {
        return true;
    }
    let pos = |x: Ref| match d.prop(x, "CFrame") {
        Some(Variant::CFrame(c)) => Some(glam::Vec3::new(c.position.x, c.position.y, c.position.z)),
        _ => None,
    };
    match (pos(r), pos(hrp)) {
        (Some(a), Some(b)) => a.distance(b) <= radius(w.time - spawned),
        _ => false,
    }
}
