//! Instance stitching under Server Authority.
//!
//! Roblox's docs: `Instance.new`, `Clone` and `Instance.fromExisting` inside
//! a simulation callback make the instance on the client at once, and when
//! the server's copy arrives the two become one. Both sides compute the
//! same id from the class, the source (the script for `Instance.new`, the
//! source instance for the other two), the simulation frame and a counter
//! per source that starts again each frame. Measured in Studio 0.749
//! (measured in Studio 0.749): all three stitch and the client keeps its own object; a
//! client-made instance the server never made is removed once the server's
//! state for its frame has arrived; one never parented raises no error.
//!
//! Here each side records `(instance, key)` as it makes one (`World.stitch`);
//! Play gathers both sides' keys before the frame's replication
//! (play_fixed_sim.rs), and replicate.rs links an arriving server instance
//! to the client's one with the same key instead of copying it.

use rbx_dom_weak::types::Ref;
use rbx_dom_weak::Ustr;
use rustc_hash::FxHashMap;

/// What an instance was made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// `Instance.new` in this script.
    Script(Ref),
    /// `Clone` / `Instance.fromExisting` of this instance.
    Instance(Ref),
}

impl Source {
    /// The same source on the other side (`map` maps this side's refs).
    pub fn mapped(self, map: &rustudio_core::RefMap) -> Option<Source> {
        Some(match self {
            Source::Script(r) => Source::Script(*map.get(&r)?),
            Source::Instance(r) => Source::Instance(*map.get(&r)?),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StitchKey {
    pub class: Ustr,
    pub source: Source,
    pub frame: u64,
    pub counter: u32,
}

/// One side's keys (`World.stitch`).
#[derive(Default, Debug)]
pub struct Stitch {
    /// Instances made per (source, frame) so far: the next one's counter.
    counters: FxHashMap<(Source, u64), u32>,
    /// Instances made in callbacks since Play last took them.
    pub made: Vec<(Ref, StitchKey)>,
}

impl Stitch {
    /// The key for an instance made now at `frame`; bumps its source's
    /// counter for the frame (older frames' counters are dropped).
    pub fn next_key(&mut self, class: Ustr, source: Source, frame: u64) -> StitchKey {
        self.counters.retain(|(_, f), _| *f >= frame);
        let n = self.counters.entry((source, frame)).or_insert(0);
        let counter = *n;
        *n += 1;
        StitchKey { class, source, frame, counter }
    }

    /// Records `r`, made now inside a callback.
    pub fn record(&mut self, r: Ref, class: Ustr, source: Source, frame: u64) {
        let key = self.next_key(class, source, frame);
        self.made.push((r, key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbx_dom_weak::ustr;

    #[test]
    fn the_counter_resets_each_frame() {
        let mut s = Stitch::default();
        let src = Source::Script(Ref::new());
        assert_eq!(s.next_key(ustr("Part"), src, 3).counter, 0);
        assert_eq!(s.next_key(ustr("Part"), src, 3).counter, 1);
        assert_eq!(s.next_key(ustr("Part"), src, 4).counter, 0);
    }

    /// Roblox's docs: two scripts with the same text make different ids.
    #[test]
    fn two_scripts_with_the_same_text_get_different_keys() {
        let mut s = Stitch::default();
        let (a, b) = (Source::Script(Ref::new()), Source::Script(Ref::new()));
        assert_ne!(s.next_key(ustr("Part"), a, 1), s.next_key(ustr("Part"), b, 1));
    }

    #[test]
    fn keys_map_to_the_other_side() {
        let (cs, ss) = (Ref::new(), Ref::new());
        let mut c2s = rustudio_core::RefMap::default();
        c2s.insert(cs, ss);
        let mut client = Stitch::default();
        let mut server = Stitch::default();
        let ck = client.next_key(ustr("Part"), Source::Script(cs), 7);
        let sk = server.next_key(ustr("Part"), Source::Script(ss), 7);
        let mapped = StitchKey { source: ck.source.mapped(&c2s).unwrap(), ..ck };
        assert_eq!(mapped, sk);
    }
}
