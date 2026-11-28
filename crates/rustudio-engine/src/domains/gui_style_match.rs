//! Native Rust StyleSheet selector parser and matcher for `gui_input.rs`.
//!
//! Replaces the per-restyle Lua `style_index` + `by_tag`/`by_name`/`by_cls` +
//! `steps_match` loop: walks a StyleLink root once in pure Rust without creating
//! per-node Lua tables/strings, matches every active rule in integer node
//! indices, and returns only matched Instances for rules that actually apply
//! properties (or pseudo-element hosts).

use std::cell::RefCell;
use std::rc::Rc;

use mlua::{Lua, Table, Value};
use rbx_dom_weak::types::{Ref, Tags, Variant};
use rbx_dom_weak::{ustr, Ustr};
use rustc_hash::{FxHashMap, FxHashSet};
use rustudio_core::doc::{self, Document};

use crate::runtime::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rel {
    Desc,
    Child,
    Self_,
    Pseudo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GuiStateMatch {
    Hover,
    Press,
    Focus,
    NonInteractable,
    Idle,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub rel: Rel,
    pub class: Option<Ustr>,
    pub name: Option<Ustr>,
    pub tags: Vec<Ustr>,
    pub states: Vec<GuiStateMatch>,
}

fn parse_state(s: &str) -> GuiStateMatch {
    if s.eq_ignore_ascii_case("hover") {
        GuiStateMatch::Hover
    } else if s.eq_ignore_ascii_case("press") {
        GuiStateMatch::Press
    } else if s.eq_ignore_ascii_case("focus") {
        GuiStateMatch::Focus
    } else if s.eq_ignore_ascii_case("noninteractable") {
        GuiStateMatch::NonInteractable
    } else if s.eq_ignore_ascii_case("idle") {
        GuiStateMatch::Idle
    } else {
        GuiStateMatch::Other
    }
}

/// Parses a Roblox StyleRule Selector string ("A, B", ">", "::", "&",
/// ClassName, .tag, #Name, :state) identically to `gui_input.luau`'s
/// `parse_selector`.
pub(crate) fn parse_selector(s: &str) -> Vec<Vec<Step>> {
    let mut alts = Vec::new();
    for alt_raw in s.split(',') {
        let mut steps = Vec::new();
        let mut rel = Rel::Desc;
        // Expand `::` and `>` with surrounding spaces, matching Luau's gsub.
        let mut expanded = String::with_capacity(alt_raw.len() + 8);
        let bytes = alt_raw.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b':' && i + 1 < bytes.len() && bytes[i + 1] == b':' {
                expanded.push_str(" :: ");
                i += 2;
            } else if bytes[i] == b'>' {
                expanded.push_str(" > ");
                i += 1;
            } else {
                expanded.push(bytes[i] as char);
                i += 1;
            }
        }
        for tok in expanded.split_ascii_whitespace() {
            match tok {
                ">" => rel = Rel::Child,
                "::" => rel = Rel::Pseudo,
                "&" => rel = Rel::Self_,
                _ => {
                    let mut step_rel = rel;
                    let mut rest = tok;
                    if let Some(stripped) = rest.strip_prefix('&') {
                        step_rel = Rel::Self_;
                        rest = stripped;
                    }
                    let mut class = None;
                    let rb = rest.as_bytes();
                    if !rb.is_empty() && (rb[0].is_ascii_alphabetic() || rb[0] == b'_') {
                        let mut end = 1;
                        while end < rb.len() && (rb[end].is_ascii_alphanumeric() || rb[end] == b'_') {
                            end += 1;
                        }
                        class = Some(ustr(&rest[..end]));
                        rest = &rest[end..];
                    }
                    let mut name = None;
                    let mut tags = Vec::new();
                    let mut states = Vec::new();
                    let rb = rest.as_bytes();
                    let mut k = 0;
                    while k < rb.len() {
                        let kind = rb[k];
                        if matches!(kind, b'.' | b'#' | b':') {
                            let start = k + 1;
                            let mut end = start;
                            while end < rb.len()
                                && (rb[end].is_ascii_alphanumeric() || rb[end] == b'_' || rb[end] == b'-')
                            {
                                end += 1;
                            }
                            if end > start {
                                let part = &rest[start..end];
                                match kind {
                                    b'.' => tags.push(ustr(part)),
                                    b'#' => name = Some(ustr(part)),
                                    b':' => states.push(parse_state(part)),
                                    _ => {}
                                }
                                k = end;
                                continue;
                            }
                        }
                        k += 1;
                    }
                    steps.push(Step { rel: step_rel, class, name, tags, states });
                    rel = Rel::Desc;
                }
            }
        }
        if !steps.is_empty() {
            alts.push(steps);
        }
    }
    alts
}

thread_local! {
    static SELECTOR_CACHE: RefCell<FxHashMap<String, Rc<Vec<Vec<Step>>>>> = RefCell::new(FxHashMap::default());
}

/// Parsed selector, shared: every StyleLink pass over every restyle reads
/// the same few dozen selectors, so they are parsed once per string.
fn cached_selector(s: &str) -> Rc<Vec<Vec<Step>>> {
    SELECTOR_CACHE.with(|c| {
        if let Some(parsed) = c.borrow().get(s) {
            return parsed.clone();
        }
        let parsed = Rc::new(parse_selector(s));
        c.borrow_mut().insert(s.to_string(), parsed.clone());
        parsed
    })
}

pub(crate) fn skip_non_ui_class(cls: &str) -> bool {
    matches!(
        cls,
        "CorePackages" | "ModuleScript" | "LocalScript" | "Script" | "LocalizationTable"
    )
}

struct StyleNode {
    r: Ref,
    class: Ustr,
    name: Ustr,
    parent: Ref,
    tags: Vec<Ustr>,
}

struct RootIndex<'a> {
    d: &'a Document,
    root: Ref,
    root_parent: Ref,
    nodes: Vec<StyleNode>,
    ref_to_idx: FxHashMap<Ref, usize>,
    by_name: FxHashMap<Ustr, Vec<usize>>,
    by_tag: FxHashMap<Ustr, Vec<usize>>,
    by_class: FxHashMap<Ustr, Vec<usize>>,
    class_cands: FxHashMap<Ustr, Vec<usize>>,
    isa_cache: FxHashMap<(Ustr, Ustr), bool>,
    hovered: FxHashSet<Ref>,
    pressed: Option<Ref>,
    focused: FxHashSet<Ref>,
}

impl<'a> RootIndex<'a> {
    fn build(
        d: &'a Document,
        root: Ref,
        hovered: FxHashSet<Ref>,
        pressed: Option<Ref>,
        focused: FxHashSet<Ref>,
    ) -> Self {
        let root_parent = d.dom.get_by_ref(root).map_or(Ref::none(), |i| i.parent());
        let mut nodes = Vec::new();
        let mut ref_to_idx = FxHashMap::default();
        let mut by_name: FxHashMap<Ustr, Vec<usize>> = FxHashMap::default();
        let mut by_tag: FxHashMap<Ustr, Vec<usize>> = FxHashMap::default();
        let mut by_class: FxHashMap<Ustr, Vec<usize>> = FxHashMap::default();
        let mut isa_cache: FxHashMap<(Ustr, Ustr), bool> = FxHashMap::default();
        let k_tags = ustr("Tags");
        let k_gui = ustr("GuiBase2d");
        let k_ui = ustr("UIBase");

        let mut stack = vec![root];
        while let Some(r) = stack.pop() {
            let Some(inst) = d.dom.get_by_ref(r) else { continue };
            let cls = inst.class;
            if skip_non_ui_class(cls.as_str()) {
                continue;
            }
            let is_styleable = *isa_cache
                .entry((cls, k_gui))
                .or_insert_with(|| doc::is_a(cls.as_str(), "GuiBase2d"))
                || *isa_cache
                    .entry((cls, k_ui))
                    .or_insert_with(|| doc::is_a(cls.as_str(), "UIBase"));
            if is_styleable {
                let idx = nodes.len();
                let name = ustr(&inst.name);
                let tags: Vec<Ustr> = match inst.properties.get(&k_tags) {
                    Some(Variant::Tags(t)) => t.iter().map(ustr).collect(),
                    Some(Variant::BinaryString(b)) => Tags::decode(b.as_ref())
                        .map(|t| t.iter().map(ustr).collect())
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                by_name.entry(name).or_default().push(idx);
                by_class.entry(cls).or_default().push(idx);
                for &t in &tags {
                    by_tag.entry(t).or_default().push(idx);
                }
                ref_to_idx.insert(r, idx);
                nodes.push(StyleNode { r, class: cls, name, parent: inst.parent(), tags });
            }
            for &child in inst.children().iter().rev() {
                stack.push(child);
            }
        }
        Self {
            d,
            root,
            root_parent,
            nodes,
            ref_to_idx,
            by_name,
            by_tag,
            by_class,
            class_cands: FxHashMap::default(),
            isa_cache,
            hovered,
            pressed,
            focused,
        }
    }

    fn is_a(&mut self, cls: Ustr, target: Ustr) -> bool {
        if cls == target {
            return true;
        }
        *self
            .isa_cache
            .entry((cls, target))
            .or_insert_with(|| doc::is_a(cls.as_str(), target.as_str()))
    }

    fn parent_of(&self, r: Ref) -> Ref {
        if let Some(&idx) = self.ref_to_idx.get(&r) {
            self.nodes[idx].parent
        } else {
            self.d.dom.get_by_ref(r).map_or(Ref::none(), |i| i.parent())
        }
    }

    fn within(&self, r: Ref) -> bool {
        if r == self.root || self.ref_to_idx.contains_key(&r) {
            return true;
        }
        r.is_some() && self.d.is_ancestor(self.root, r)
    }

    fn gui_state(&self, r: Ref) -> GuiStateMatch {
        if matches!(self.d.prop(r, "Interactable"), Some(Variant::Bool(false))) {
            return GuiStateMatch::NonInteractable;
        }
        if self.pressed == Some(r) {
            return GuiStateMatch::Press;
        }
        if self.hovered.contains(&r) {
            return GuiStateMatch::Hover;
        }
        GuiStateMatch::Idle
    }

    fn compound_matches(&mut self, step: &Step, r: Ref) -> bool {
        let idx = self.ref_to_idx.get(&r).copied();
        let (cls, name) = match idx {
            Some(i) => (self.nodes[i].class, self.nodes[i].name),
            None => {
                let Some(inst) = self.d.dom.get_by_ref(r) else { return false };
                (inst.class, ustr(&inst.name))
            }
        };
        if let Some(target_cls) = step.class {
            if !self.is_a(cls, target_cls) {
                return false;
            }
        }
        if let Some(target_name) = step.name {
            if name != target_name {
                return false;
            }
        }
        if !step.tags.is_empty() {
            match idx {
                Some(i) => {
                    let ntags = &self.nodes[i].tags;
                    if ntags.is_empty() {
                        return false;
                    }
                    for t in &step.tags {
                        if !ntags.contains(t) {
                            return false;
                        }
                    }
                }
                None => {
                    let Some(inst) = self.d.dom.get_by_ref(r) else { return false };
                    let k_tags = ustr("Tags");
                    let has = |t: Ustr| match inst.properties.get(&k_tags) {
                        Some(Variant::Tags(ts)) => ts.iter().any(|x| x == t.as_str()),
                        Some(Variant::BinaryString(b)) => {
                            Tags::decode(b.as_ref()).is_ok_and(|ts| ts.iter().any(|x| x == t.as_str()))
                        }
                        _ => false,
                    };
                    for &t in &step.tags {
                        if !has(t) {
                            return false;
                        }
                    }
                }
            }
        }
        if !step.states.is_empty() {
            let k_gui_obj = ustr("GuiObject");
            if !self.is_a(cls, k_gui_obj) {
                return false;
            }
            let st = self.gui_state(r);
            for &want in &step.states {
                if want == GuiStateMatch::Focus {
                    if !self.focused.contains(&r) {
                        return false;
                    }
                } else if want != st {
                    return false;
                }
            }
        }
        true
    }

    fn steps_match(&mut self, steps: &[Step], r: Ref, scopes: Option<&FxHashSet<Ref>>) -> bool {
        fn from(
            this: &mut RootIndex<'_>,
            steps: &[Step],
            i: usize,
            node: Ref,
            scopes: Option<&FxHashSet<Ref>>,
        ) -> bool {
            let c = &steps[i];
            if !this.compound_matches(c, node) {
                return false;
            }
            if i == 0 {
                if let Some(sc) = scopes {
                    return match c.rel {
                        Rel::Self_ => sc.contains(&node),
                        Rel::Child => {
                            let p = this.parent_of(node);
                            p.is_some() && sc.contains(&p)
                        }
                        Rel::Desc | Rel::Pseudo => {
                            let mut p = this.parent_of(node);
                            while p.is_some() && p != this.root_parent {
                                if sc.contains(&p) {
                                    return true;
                                }
                                p = this.parent_of(p);
                            }
                            false
                        }
                    };
                }
                if c.rel == Rel::Child {
                    return this.parent_of(node) == this.root;
                }
                return this.within(node);
            }
            let mut p = this.parent_of(node);
            if c.rel == Rel::Child {
                return p.is_some() && from(this, steps, i - 1, p, scopes);
            }
            while p.is_some() && this.within(p) {
                if from(this, steps, i - 1, p, scopes) {
                    return true;
                }
                p = this.parent_of(p);
            }
            false
        }
        !steps.is_empty() && from(self, steps, steps.len() - 1, r, scopes)
    }

    /// Returns candidate node indices for the rightmost compound `step`, or
    /// `None` when no node can match, or `Some(Err(()))` meaning scan all nodes.
    fn candidates_for(&mut self, step: &Step) -> Option<Result<Vec<usize>, ()>> {
        if let Some(name) = step.name {
            return self.by_name.get(&name).map(|v| Ok(v.clone()));
        }
        if !step.tags.is_empty() {
            let mut best: Option<&Vec<usize>> = None;
            for t in &step.tags {
                let list = self.by_tag.get(t)?;
                if best.is_none_or(|b| list.len() < b.len()) {
                    best = Some(list);
                }
            }
            return best.map(|v| Ok(v.clone()));
        }
        if let Some(cls) = step.class {
            if let Some(cached) = self.class_cands.get(&cls) {
                return if cached.is_empty() { None } else { Some(Ok(cached.clone())) };
            }
            let classes: Vec<Ustr> = self.by_class.keys().copied().collect();
            let mut out = Vec::new();
            for c in classes {
                if self.is_a(c, cls) {
                    if let Some(list) = self.by_class.get(&c) {
                        out.extend_from_slice(list);
                    }
                }
            }
            let empty = out.is_empty();
            self.class_cands.insert(cls, out.clone());
            return if empty { None } else { Some(Ok(out)) };
        }
        if self.nodes.is_empty() {
            None
        } else {
            Some(Err(()))
        }
    }
}

struct RuleSpec {
    /// `None` for an empty selector (the rule matches nothing itself).
    alts: Option<Rc<Vec<Vec<Step>>>>,
    parent_idx: Option<usize>, // 0-based
    active: bool,
    emit: bool,
}

/// Native StyleSheet matching for one StyleLink root.
/// `rules_tbl`: 1-based sequence of `{ sel, parent, active, emit }`.
/// `focused_list`: sequence of currently focused/selected Instances.
/// Returns `(matched_by_rule, pseudo_by_rule, need_hover)`:
/// - `matched_by_rule[rule_i]` = 1-based sequence of matched Instances (only for `emit == true`).
/// - `pseudo_by_rule[rule_i]` = 1-based sequence of `{ host_inst, pseudo_class }`.
/// - `need_hover`: true if any active rule uses a GuiState pseudo-class.
pub(crate) fn match_root(
    lua: &Lua,
    root_val: Value,
    rules_tbl: Table,
    focused_list: Vec<Value>,
) -> mlua::Result<(Table, Table, bool)> {
    let matched_out = lua.create_table()?;
    let pseudo_out = lua.create_table()?;
    let Some(root_r) = opt_inst(&root_val) else {
        return Ok((matched_out, pseudo_out, false));
    };
    let _scope = rustudio_core::bench::scope("input_style_match_native");
    let focused: FxHashSet<Ref> = focused_list.iter().filter_map(opt_inst).collect();
    let rule_count = rules_tbl.raw_len();
    let mut specs = Vec::with_capacity(rule_count);
    for i in 1..=rule_count {
        let rt: Table = rules_tbl.raw_get(i)?;
        let sel: Option<mlua::String> = rt.raw_get("sel").unwrap_or(None);
        let alts = match &sel {
            Some(s) => {
                let s = s.to_str()?;
                (!s.is_empty()).then(|| cached_selector(&s))
            }
            None => None,
        };
        let parent_1: Option<usize> = rt.raw_get("parent").ok();
        let active: bool = rt.raw_get("active").unwrap_or(true);
        let emit: bool = rt.raw_get("emit").unwrap_or(false);
        specs.push(RuleSpec {
            alts,
            parent_idx: parent_1.and_then(|p| p.checked_sub(1)),
            active,
            emit,
        });
    }
    let (hovered, pressed) = {
        let sh = crate::gui::share();
        (sh.hovered.iter().copied().collect::<FxHashSet<_>>(), sh.pressed)
    };
    let (results, pseudos, need_hover) = {
        let w = world(lua)?;
        let d = w.d();
        let mut idx = RootIndex::build(d, root_r, hovered, pressed, focused);
        let k_gui_base = ustr("GuiBase2d");
        let mut scopes_of: Vec<FxHashSet<Ref>> = vec![FxHashSet::default(); specs.len()];
        let mut results: Vec<(usize, Vec<Ref>)> = Vec::new();
        let mut pseudos: Vec<(usize, Vec<(Ref, Ustr)>)> = Vec::new();
        let mut need_hover = false;

        for (ri, spec) in specs.iter().enumerate() {
            if !spec.active {
                continue;
            }
            let Some(alts) = &spec.alts else { continue };
            if let Some(pi) = spec.parent_idx {
                if scopes_of[pi].is_empty() {
                    continue;
                }
            }
            let mut matched_set: FxHashSet<Ref> = FxHashSet::default();
            let mut matched_list: Vec<Ref> = Vec::new();
            let mut pseudo_list: Vec<(Ref, Ustr)> = Vec::new();
            let parent_scopes = spec.parent_idx.map(|pi| &scopes_of[pi]);

            for alt in alts.iter() {
                for st in alt {
                    if !st.states.is_empty() {
                        need_hover = true;
                    }
                }
                let Some(last) = alt.last() else { continue };
                if last.rel == Rel::Pseudo {
                    let Some(pcls) = last.class else { continue };
                    if alt.len() == 1 {
                        if let Some(sc) = parent_scopes {
                            for &r in sc {
                                let cls = idx
                                    .ref_to_idx
                                    .get(&r)
                                    .map(|&i| idx.nodes[i].class)
                                    .or_else(|| idx.d.class_of(r));
                                if cls.is_some_and(|c| idx.is_a(c, k_gui_base)) {
                                    pseudo_list.push((r, pcls));
                                }
                            }
                        }
                    } else {
                        let prefix = &alt[..alt.len() - 1];
                        let Some(cands) = idx.candidates_for(prefix.last().unwrap()) else {
                            continue;
                        };
                        match cands {
                            Ok(list) => {
                                for ni in list {
                                    let r = idx.nodes[ni].r;
                                    let cls = idx.nodes[ni].class;
                                    if idx.is_a(cls, k_gui_base)
                                        && idx.steps_match(prefix, r, parent_scopes)
                                    {
                                        pseudo_list.push((r, pcls));
                                    }
                                }
                            }
                            Err(()) => {
                                for ni in 0..idx.nodes.len() {
                                    let r = idx.nodes[ni].r;
                                    let cls = idx.nodes[ni].class;
                                    if idx.is_a(cls, k_gui_base)
                                        && idx.steps_match(prefix, r, parent_scopes)
                                    {
                                        pseudo_list.push((r, pcls));
                                    }
                                }
                            }
                        }
                    }
                } else {
                    let Some(cands) = idx.candidates_for(last) else { continue };
                    match cands {
                        Ok(list) => {
                            for ni in list {
                                let r = idx.nodes[ni].r;
                                if !matched_set.contains(&r)
                                    && idx.steps_match(alt, r, parent_scopes)
                                {
                                    matched_set.insert(r);
                                    matched_list.push(r);
                                }
                            }
                        }
                        Err(()) => {
                            for ni in 0..idx.nodes.len() {
                                let r = idx.nodes[ni].r;
                                if !matched_set.contains(&r)
                                    && idx.steps_match(alt, r, parent_scopes)
                                {
                                    matched_set.insert(r);
                                    matched_list.push(r);
                                }
                            }
                        }
                    }
                }
            }
            if !matched_set.is_empty() {
                if spec.emit {
                    results.push((ri + 1, matched_list));
                }
                scopes_of[ri] = matched_set;
            }
            if !pseudo_list.is_empty() {
                pseudos.push((ri + 1, pseudo_list));
            }
        }
        (results, pseudos, need_hover)
    };

    for (rule_i, refs) in results {
        let t = lua.create_table_with_capacity(refs.len(), 0)?;
        for (i, r) in refs.into_iter().enumerate() {
            t.raw_set(i + 1, inst_value(lua, r)?)?;
        }
        matched_out.raw_set(rule_i, t)?;
    }
    for (rule_i, hosts) in pseudos {
        let t = lua.create_table_with_capacity(hosts.len(), 0)?;
        for (i, (r, pcls)) in hosts.into_iter().enumerate() {
            let pair = lua.create_table_with_capacity(2, 0)?;
            pair.raw_set(1, inst_value(lua, r)?)?;
            pair.raw_set(2, pcls.as_str())?;
            t.raw_set(i + 1, pair)?;
        }
        pseudo_out.raw_set(rule_i, t)?;
    }
    Ok((matched_out, pseudo_out, need_hover))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_compound_child_pseudo_and_state_selectors() {
        let alts = parse_selector("Frame.card#Main > TextLabel:hover, &.active::UIStroke");
        assert_eq!(alts.len(), 2);
        assert_eq!(alts[0].len(), 2);
        assert_eq!(alts[0][0].rel, Rel::Desc);
        assert_eq!(alts[0][0].class, Some(ustr("Frame")));
        assert_eq!(alts[0][0].tags, vec![ustr("card")]);
        assert_eq!(alts[0][0].name, Some(ustr("Main")));
        assert_eq!(alts[0][1].rel, Rel::Child);
        assert_eq!(alts[0][1].class, Some(ustr("TextLabel")));
        assert_eq!(alts[0][1].states, vec![GuiStateMatch::Hover]);
        assert_eq!(alts[1].len(), 2);
        assert_eq!(alts[1][0].rel, Rel::Self_);
        assert_eq!(alts[1][0].tags, vec![ustr("active")]);
        assert_eq!(alts[1][1].rel, Rel::Pseudo);
        assert_eq!(alts[1][1].class, Some(ustr("UIStroke")));
    }
}
