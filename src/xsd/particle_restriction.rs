//! Necessary conditions for complex content restriction (Structures
//! §3.4.6.4). Project each language onto its total length and the count
//! of each expanded name. A wider projection proves non-containment.
//! Compare default bindings at reachable offsets as well. A position
//! interval can lose correlations between choices and gaps in repeated
//! groups, so these checks do not prove general language inclusion.

use super::types::*;
use super::validation::SubstitutionCheck;
use super::wildcard::{mode_subsumes, namespace_subset, wildcard_allows_namespace};
use super::XsdValidator;
use crate::{Document, XmlError, XmlResult};
use std::collections::{HashMap, HashSet};

type Name<'a> = (Option<&'a str>, &'a str);
type NamedDecl<'a> = (Name<'a>, &'a ElementDecl);

#[derive(Clone, Copy)]
struct Range {
    min: u128,
    max: u128,
    /// True when every integer in `min..=max` is an attainable word length.
    contiguous: bool,
}

impl Default for Range {
    fn default() -> Self {
        Self {
            min: 0,
            max: 0,
            contiguous: true,
        }
    }
}

impl Range {
    const ONE: Self = Self {
        min: 1,
        max: 1,
        contiguous: true,
    };

    fn merge(&mut self, other: Self, choice: bool) {
        if choice {
            let touching =
                self.min <= other.max.saturating_add(1) && other.min <= self.max.saturating_add(1);
            self.min = self.min.min(other.min);
            self.max = self.max.max(other.max);
            self.contiguous = self.contiguous && other.contiguous && touching;
        } else {
            self.min = self.min.saturating_add(other.min);
            self.max = self.max.saturating_add(other.max);
            self.contiguous = self.contiguous && other.contiguous;
        }
    }

    fn repeat(&mut self, min: u64, max: MaxOccurs) {
        let a = self.min;
        let b = self.max;
        let was_contiguous = self.contiguous;
        self.min = a.saturating_mul(min.into());
        // Saturation is monotone. An overflow can hide a difference but
        // cannot reverse the order of two counts. Zero times infinity is zero.
        self.max = b.saturating_mul(match max {
            MaxOccurs::Bounded(n) => n.into(),
            MaxOccurs::Unbounded => u128::MAX,
        });
        self.contiguous = match max {
            MaxOccurs::Bounded(0) => true,
            MaxOccurs::Bounded(1) => {
                if min == 1 {
                    was_contiguous
                } else {
                    was_contiguous && a <= 1
                }
            }
            _ => {
                if self.min == self.max {
                    true
                } else if !was_contiguous {
                    false
                } else if a == b || min == 0 {
                    a <= 1
                } else {
                    // Adjacent powers k and k+1 touch/overlap for all k >= min
                    // iff (min + 1) * a <= min * b + 1.
                    let lhs = u128::from(min)
                        .checked_add(1)
                        .and_then(|k| k.checked_mul(a));
                    let rhs = u128::from(min)
                        .checked_mul(b)
                        .and_then(|x| x.checked_add(1));
                    matches!((lhs, rhs), (Some(l), Some(r)) if l <= r)
                }
            }
        };
    }

    fn includes(self, other: Self) -> bool {
        self.min <= other.min && other.max <= self.max
    }
}

/// Only a sequence with each name at a single position imposes a
/// global rank. A repeated multi-name sequence or an all group can
/// produce both relative orders. Choices need a richer representation.
#[derive(Default)]
enum Order<'a> {
    Linear(Vec<Name<'a>>),
    Both,
    #[default]
    Unknown,
}

impl Order<'_> {
    fn includes(&self, derived: &Self) -> bool {
        let Self::Linear(names) = self else {
            return true;
        };
        let ranks: HashMap<_, _> = names
            .iter()
            .enumerate()
            .map(|(i, name)| (*name, i))
            .collect();
        if ranks.len() != names.len() {
            return true;
        }
        match derived {
            Self::Linear(items) => items.iter().filter_map(|name| ranks.get(name)).is_sorted(),
            Self::Both => false,
            Self::Unknown => true,
        }
    }
}

/// Possible zero-based offsets of a term. The endpoints are witnesses;
/// `step == 1` marks a contiguous interval, `step > 1` marks an exact
/// arithmetic progression (from fixed-width repetition), and `step == 0`
/// marks a sparse range where only `first` and `last` are guaranteed.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Positions {
    first: u128,
    last: u128,
    step: u128,
}

impl Default for Positions {
    fn default() -> Self {
        Self {
            first: 0,
            last: 0,
            step: 1,
        }
    }
}

impl Positions {
    fn contains(self, index: u128) -> bool {
        self.first <= index
            && index <= self.last
            // Saturation loses the residue. An unknown stride likewise
            // cannot rule out a base binding inside its range.
            && (index == u128::MAX || self.step <= 1 || (index - self.first).is_multiple_of(self.step))
    }

    fn shift_by(&mut self, prefix: Range) {
        self.first = self.first.saturating_add(prefix.min);
        self.last = self.last.saturating_add(prefix.max);
        if prefix.min == prefix.max {
            return;
        }
        let span = prefix.max.saturating_sub(prefix.min).saturating_add(1);
        if prefix.contiguous && self.step != 0 && span >= self.step {
            self.step = 1;
        } else {
            self.step = 0;
        }
    }

    fn repeat_by(&mut self, term: Range, max: MaxOccurs) {
        let shift = match max {
            MaxOccurs::Bounded(n) => term.max.saturating_mul(u128::from(n - 1)),
            MaxOccurs::Unbounded => u128::MAX,
        };
        if shift == 0 {
            return;
        }
        let single = self.first == self.last;
        let span = self.last - self.first;
        self.last = self.last.saturating_add(shift);
        if term.min == term.max {
            if single {
                self.step = term.min;
            } else if span.checked_add(self.step) != Some(term.min) {
                // Nested repetitions preserve the stride only if the next
                // copy starts exactly one step after the previous copy.
                self.step = 0;
            }
        } else if self.step == 1 && term.contiguous && term.min <= 1 {
            self.step = 1;
        } else {
            self.step = 0;
        }
    }

    fn next_at_or_after(self, target: u128) -> Option<u128> {
        if target <= self.first {
            return Some(self.first);
        }
        if target > self.last || self.step == 0 {
            return None;
        }
        if self.step == 1 {
            return Some(target);
        }
        let rem = (target - self.first) % self.step;
        let aligned = if rem == 0 {
            target
        } else {
            target.checked_add(self.step - rem)?
        };
        (aligned <= self.last).then_some(aligned)
    }

    /// Partition at changes to the active ranges. Within each part a
    /// fixed-width repetition can still leave holes between its endpoints.
    fn check(
        self,
        candidates: impl Iterator<Item = Self>,
        mut test: impl FnMut(u128) -> bool,
    ) -> bool {
        if self.first == self.last {
            return test(self.first);
        }
        if self.step == 0 {
            return test(self.first) && test(self.last);
        }
        let end = self.last.saturating_add(1);
        let mut boundaries = vec![self.first, end];
        let mut strides = Vec::new();
        for p in candidates {
            if p.last < self.first || p.first >= end {
                continue;
            }
            if p.first > self.first {
                boundaries.push(p.first);
            }
            if p.last < self.last {
                boundaries.push(p.last + 1);
            }
            if p.step > 1 && !self.step.is_multiple_of(p.step) {
                strides.push(p.step);
            }
        }
        boundaries.sort_unstable();
        boundaries.dedup();
        for pair in boundaries.windows(2) {
            let Some(start) = self.next_at_or_after(pair[0]) else {
                break;
            };
            // For a common stride, k candidates cover at most k residues.
            // Check one cycle or k+1 offsets, whichever comes first. With
            // unrelated strides this remains a necessary condition, without
            // expanding an arbitrarily large combined period.
            let mut i = start;
            for _ in 0..=strides.len() {
                if i >= pair[1] {
                    break;
                }
                if !test(i) {
                    return false;
                }
                i = i.saturating_add(self.step);
                if strides.iter().all(|&step| (i - start).is_multiple_of(step)) {
                    break;
                }
            }
        }
        self.last != u128::MAX || self.next_at_or_after(self.last).is_none_or(test)
    }
}

/// An explicit element declaration that takes precedence over a wildcard
/// at the recorded offsets.
struct Shadow<'a> {
    name: Name<'a>,
    decl: &'a ElementDecl,
    positions: Positions,
}

struct Wildcard<'a> {
    ns: &'a NamespaceConstraint,
    mode: &'a ProcessContents,
    positions: Positions,
    shadows: Vec<Shadow<'a>>,
}

impl<'a> Wildcard<'a> {
    fn add_shadow(&mut self, name: Name<'a>, decl: &'a ElementDecl, positions: Positions) {
        if !wildcard_allows_namespace(self.ns, name.0) {
            return;
        }
        if self.shadows.iter().any(|s| {
            s.name == name
                && std::sync::Arc::ptr_eq(&s.decl.origin, &decl.origin)
                && s.positions == positions
        }) {
            return;
        }
        self.shadows.push(Shadow {
            name,
            decl,
            positions,
        });
    }

    fn shift_by(&mut self, prefix: Range) {
        let orig = self.positions;
        self.positions.shift_by(prefix);
        if prefix.min == prefix.max {
            for s in &mut self.shadows {
                s.positions.shift_by(prefix);
            }
            return;
        }
        let min_shift = Range {
            min: prefix.min,
            max: prefix.min,
            contiguous: true,
        };
        self.shadows.retain_mut(|s| {
            if s.positions == orig {
                s.positions.shift_by(prefix);
                true
            } else if s.positions.first == orig.first {
                s.positions.shift_by(min_shift);
                true
            } else {
                false
            }
        });
    }

    fn repeat_by(&mut self, term: Range, max: MaxOccurs) {
        let orig = self.positions;
        self.positions.repeat_by(term, max);
        self.shadows.retain_mut(|s| {
            if s.positions == orig {
                s.positions.repeat_by(term, max);
                true
            } else {
                s.positions.first == orig.first
            }
        });
    }

    fn is_shadowed_at(&self, name: Name<'a>, index: u128) -> bool {
        self.shadows
            .iter()
            .any(|s| s.name == name && s.positions.contains(index))
    }
}

struct Elements<'a> {
    count: Range,
    bindings: Vec<(Positions, &'a ElementDecl)>,
}

#[derive(Default)]
struct Projection<'a> {
    total: Range,
    order: Order<'a>,
    names: HashMap<Name<'a>, Elements<'a>>,
    wildcards: Vec<Wildcard<'a>>,
    first_elements: Vec<NamedDecl<'a>>,
    first_wildcards: Vec<usize>,
}

impl<'a> Projection<'a> {
    fn element(validator: &'a XsdValidator, decl: &'a ElementDecl) -> Option<Self> {
        let mut result = Self {
            total: Range::ONE,
            ..Self::default()
        };
        let key = decl
            .is_ref
            .then(|| (decl.namespace.clone(), decl.name.clone()));
        let head = key
            .as_ref()
            .and_then(|k| validator.elements.get(k))
            .unwrap_or(decl);
        let members = key
            .as_ref()
            .and_then(|k| validator.substitution_groups.get(k));
        for d in std::iter::once(head).chain(
            members
                .into_iter()
                .flatten()
                .map(|k| &validator.elements[k]),
        ) {
            if !d.is_abstract {
                let name = (d.namespace.as_deref(), d.name.as_str());
                result.names.insert(
                    name,
                    Elements {
                        count: Range::ONE,
                        bindings: vec![(Positions::default(), d)],
                    },
                );
                result.first_elements.push((name, d));
            }
        }
        if result.names.len() > 1 {
            for range in result.names.values_mut() {
                range.count.min = 0;
            }
        }
        if result.names.len() == 1 {
            result.order = Order::Linear(result.names.keys().copied().collect());
        }
        (!result.names.is_empty()).then_some(result)
    }

    // None is the empty language. A default projection represents the
    // language containing only the empty word.
    fn repeat(term: Option<Self>, min: u64, max: MaxOccurs) -> Option<Self> {
        if matches!(max, MaxOccurs::Bounded(0)) {
            return Some(Self::default());
        }
        let Some(mut term) = term else {
            return (min == 0).then(Self::default);
        };
        if !matches!(max, MaxOccurs::Bounded(1)) {
            term.allow_reordering();
            let orig_total = term.total;
            for items in term.names.values_mut() {
                for (pos, _) in &mut items.bindings {
                    pos.repeat_by(orig_total, max);
                }
            }
            for wc in &mut term.wildcards {
                wc.repeat_by(orig_total, max);
            }
        }
        term.total.repeat(min, max);
        for range in term.names.values_mut() {
            range.count.repeat(min, max);
        }
        Some(term)
    }

    fn unordered(&mut self) {
        self.allow_reordering();
        let last = match self.total.max {
            u128::MAX => u128::MAX,
            n => n.saturating_sub(1),
        };
        let all_pos = Positions {
            first: 0,
            last,
            step: 1,
        };
        for items in self.names.values_mut() {
            for (pos, _) in &mut items.bindings {
                *pos = all_pos;
            }
        }
        for wc in &mut self.wildcards {
            wc.positions = all_pos;
            wc.shadows.clear();
            for (&name, items) in &self.names {
                for &(_, decl) in &items.bindings {
                    wc.add_shadow(name, decl, all_pos);
                }
            }
        }
        self.first_elements.clear();
        for (&name, items) in &self.names {
            for &(_, decl) in &items.bindings {
                self.first_elements.push((name, decl));
            }
        }
        self.first_wildcards = (0..self.wildcards.len()).collect();
    }

    fn allow_reordering(&mut self) {
        if self.names.len() > 1 && matches!(self.order, Order::Linear(_)) {
            self.order = Order::Both;
        }
    }

    fn group(
        validator: &'a XsdValidator,
        particles: impl Iterator<Item = &'a Particle>,
        choice: bool,
        min: u64,
        max: MaxOccurs,
    ) -> Option<Self> {
        let mut result = Self::default();
        if !choice {
            result.order = Order::Linear(Vec::new());
        }
        let mut branches = 0;
        // Count appearances instead of scanning all prior names for every
        // alternative. A name missing from any live branch has minimum zero.
        let mut appearances = HashMap::new();
        // Choice branches' first terms compete with every other branch's first
        // wildcards at offset 0.
        let mut choice_branches: Vec<(Vec<NamedDecl<'a>>, Vec<usize>)> = Vec::new();
        // In a sequence, optional or repeatable elements immediately preceding
        // a particle shadow its first wildcards at the offsets where they can
        // still be matched instead of skipping to the wildcard.
        let mut skippable: Vec<(Name<'a>, &'a ElementDecl, Positions)> = Vec::new();
        for p in particles {
            if matches!(p.max_occurs, MaxOccurs::Bounded(0)) {
                continue;
            }
            let term = match &p.kind {
                ParticleKind::Element(decl) => Self::element(validator, decl),
                ParticleKind::Any {
                    namespace_constraint,
                    process_contents,
                } => Some(Self {
                    total: Range::ONE,
                    wildcards: vec![Wildcard {
                        ns: namespace_constraint,
                        mode: process_contents,
                        positions: Positions::default(),
                        shadows: Vec::new(),
                    }],
                    first_wildcards: vec![0],
                    ..Self::default()
                }),
                ParticleKind::Sequence(ps) | ParticleKind::Choice(ps) => Self::group(
                    validator,
                    ps.iter(),
                    matches!(p.kind, ParticleKind::Choice(_)),
                    1,
                    MaxOccurs::Bounded(1),
                ),
            };
            let Some(mut child) = Self::repeat(term, p.min_occurs, p.max_occurs) else {
                if choice {
                    continue;
                }
                return Self::repeat(None, min, max);
            };
            let prev_total = result.total;
            if !choice && prev_total.max != 0 {
                for items in child.names.values_mut() {
                    for (pos, _) in &mut items.bindings {
                        pos.shift_by(prev_total);
                    }
                }
                for wc in &mut child.wildcards {
                    wc.shift_by(prev_total);
                }
            }
            if !choice && !skippable.is_empty() {
                for &wc_idx in &child.first_wildcards {
                    for &(name, decl, pos) in &skippable {
                        child.wildcards[wc_idx].add_shadow(name, decl, pos);
                    }
                }
            }
            let wc_offset = result.wildcards.len();
            if choice {
                let first_wcs: Vec<usize> = child
                    .first_wildcards
                    .iter()
                    .map(|&i| i + wc_offset)
                    .collect();
                choice_branches.push((child.first_elements.clone(), first_wcs.clone()));
                result.first_elements.extend(child.first_elements);
                result.first_wildcards.extend(first_wcs);
            } else {
                if prev_total.min == 0 {
                    result
                        .first_elements
                        .extend(child.first_elements.iter().copied());
                    result
                        .first_wildcards
                        .extend(child.first_wildcards.iter().map(|&i| i + wc_offset));
                }
                if child.total.min > 0 {
                    skippable.clear();
                }
                let is_elem = matches!(p.kind, ParticleKind::Element(_));
                if is_elem {
                    let repeatable = match p.max_occurs {
                        MaxOccurs::Unbounded => true,
                        MaxOccurs::Bounded(m) => m > p.min_occurs,
                    };
                    if repeatable {
                        let lo = prev_total.min.saturating_add(u128::from(p.min_occurs));
                        let hi = match p.max_occurs {
                            MaxOccurs::Unbounded => u128::MAX,
                            MaxOccurs::Bounded(m) => {
                                prev_total.min.saturating_add(u128::from(m - 1))
                            }
                        };
                        let pos = Positions {
                            first: lo,
                            last: hi,
                            step: 1,
                        };
                        for &(name, decl) in &child.first_elements {
                            skippable.push((name, decl, pos));
                        }
                    }
                } else if child.total.min == 0 {
                    let pos = Positions {
                        first: prev_total.min,
                        last: prev_total.min,
                        step: 1,
                    };
                    for &(name, decl) in &child.first_elements {
                        skippable.push((name, decl, pos));
                    }
                }
            }
            if branches == 0 {
                result.total = child.total;
            } else {
                result.total.merge(child.total, choice);
            }
            branches += 1;
            if choice {
                result.order = match (&result.order, child.order) {
                    (_, order) if branches == 1 => order,
                    (Order::Both, _) | (_, Order::Both) => Order::Both,
                    _ => Order::Unknown,
                };
            } else {
                match (&mut result.order, child.order) {
                    (Order::Linear(names), Order::Linear(items)) => names.extend(items),
                    (Order::Both, _) | (_, Order::Both) => result.order = Order::Both,
                    _ => result.order = Order::Unknown,
                }
            }
            result.wildcards.extend(child.wildcards);
            for (name, range) in child.names {
                if choice {
                    *appearances.entry(name).or_insert(0usize) += 1;
                }
                if let Some(prior) = result.names.get_mut(&name) {
                    prior.count.merge(range.count, choice);
                    prior.bindings.extend(range.bindings);
                } else {
                    result.names.insert(name, range);
                }
            }
        }
        if choice {
            if branches == 0 {
                return Self::repeat(None, min, max);
            }
            if branches > 1 {
                for (i, (_, wcs)) in choice_branches.iter().enumerate() {
                    if wcs.is_empty() {
                        continue;
                    }
                    for (j, (elems, _)) in choice_branches.iter().enumerate() {
                        if i == j {
                            continue;
                        }
                        for &wc_idx in wcs {
                            for &(name, decl) in elems {
                                result.wildcards[wc_idx].add_shadow(
                                    name,
                                    decl,
                                    Positions::default(),
                                );
                            }
                        }
                    }
                }
            }
            for (name, n) in appearances {
                if n < branches {
                    result.names.get_mut(&name).unwrap().count.min = 0;
                }
            }
        }
        Self::repeat(Some(result), min, max)
    }

    fn model(validator: &'a XsdValidator, content: &'a ContentModel) -> Option<Self> {
        match content {
            ContentModel::Sequence(ps, min, max) | ContentModel::Choice(ps, min, max) => {
                Self::group(
                    validator,
                    ps.iter(),
                    matches!(content, ContentModel::Choice(..)),
                    *min,
                    *max,
                )
            }
            ContentModel::All(ps, min) => {
                let mut all =
                    Self::group(validator, ps.iter(), false, *min, MaxOccurs::Bounded(1))?;
                all.unordered();
                Some(all)
            }
            ContentModel::Empty | ContentModel::SimpleContent(_) => Some(Self::default()),
            ContentModel::Any => Some(Self {
                total: Range {
                    min: 0,
                    max: u128::MAX,
                    contiguous: true,
                },
                wildcards: vec![Wildcard {
                    ns: &NamespaceConstraint::Any,
                    mode: &ProcessContents::Lax,
                    positions: Positions {
                        first: 0,
                        last: u128::MAX,
                        step: 1,
                    },
                    shadows: Vec::new(),
                }],
                first_wildcards: vec![0],
                order: Order::Unknown,
                ..Self::default()
            }),
        }
    }

    fn includes_shape(&self, derived: &Self) -> bool {
        self.total.includes(derived.total)
            && self.order.includes(&derived.order)
            && self.names.iter().all(|(name, base)| {
                derived.names.get(name).map_or(0, |d| d.count.min) >= base.count.min
            })
            && derived.names.iter().all(|(name, items)| {
                self.names
                    .get(name)
                    .is_some_and(|base| items.count.max <= base.count.max)
                    || self
                        .wildcards
                        .iter()
                        .any(|wc| wildcard_allows_namespace(wc.ns, name.0))
            })
    }

    fn bindings(&self, name: Name<'a>) -> &[(Positions, &'a ElementDecl)] {
        self.names.get(&name).map_or(&[], |v| v.bindings.as_slice())
    }

    fn includes_bindings(
        &self,
        validator: &XsdValidator,
        schema: &Document,
        derived: &Self,
    ) -> bool {
        for (&name, elements) in &derived.names {
            let base = self.bindings(name);
            // §3.4.6.3(4): a wildcard cannot bypass an existing locally
            // declared type. Element consistency gives one type per name.
            if !self.wildcards.is_empty() {
                if let (Some((_, inherited)), Some((_, child))) =
                    (base.first(), elements.bindings.first())
                {
                    if !validator.element_type_restricts(inherited, child) {
                        return false;
                    }
                }
            }
            for &(positions, child) in &elements.bindings {
                let candidates =
                    base.iter()
                        .map(|(p, _)| *p)
                        .chain(self.wildcards.iter().flat_map(|wc| {
                            std::iter::once(wc.positions).chain(
                                wc.shadows
                                    .iter()
                                    .filter(move |s| s.name == name)
                                    .map(|s| s.positions),
                            )
                        }));
                if !positions.check(candidates, |i| {
                    base.iter()
                        .any(|(p, d)| p.contains(i) && validator.element_subsumes(schema, d, child))
                        || self.wildcards.iter().any(|wc| {
                            wc.positions.contains(i)
                                && wildcard_allows_namespace(wc.ns, name.0)
                                && !wc.is_shadowed_at(name, i)
                                && match wc.mode {
                                    ProcessContents::Skip => true,
                                    mode => validator
                                        .lookup_element(name.0, name.1)
                                        .map_or(*mode == ProcessContents::Lax, |d| {
                                            validator.element_subsumes(schema, d, child)
                                        }),
                                }
                        })
                }) {
                    return false;
                }
            }
        }

        for wc in &derived.wildcards {
            let candidates = self
                .wildcards
                .iter()
                .flat_map(|b| {
                    std::iter::once(b.positions).chain(b.shadows.iter().map(|s| s.positions))
                })
                .chain(wc.shadows.iter().map(|s| s.positions));
            if !wc.positions.check(candidates, |i| {
                let covering: Vec<&Wildcard<'a>> = self
                    .wildcards
                    .iter()
                    .filter(|b| b.positions.contains(i) && mode_subsumes(b.mode, wc.mode))
                    .collect();
                if !namespace_subset(wc.ns, covering.iter().map(|b| b.ns)) {
                    return false;
                }
                // Check explicit elements that shadow every covering base
                // wildcard at this offset.
                let mut checked = HashSet::new();
                for b in &covering {
                    for s in &b.shadows {
                        if !s.positions.contains(i)
                            || !wildcard_allows_namespace(wc.ns, s.name.0)
                            || !checked.insert(s.name)
                            || wc.is_shadowed_at(s.name, i)
                        {
                            continue;
                        }
                        // An unshadowed covering base wildcard for this name
                        // means another branch allows it without `s.decl`.
                        if covering.iter().any(|other| {
                            wildcard_allows_namespace(other.ns, s.name.0)
                                && !other.is_shadowed_at(s.name, i)
                        }) {
                            continue;
                        }
                        let subsumed = match wc.mode {
                            ProcessContents::Skip => false,
                            ProcessContents::Lax => validator
                                .lookup_element(s.name.0, s.name.1)
                                .is_some_and(|g| {
                                    covering.iter().any(|other| {
                                        other.shadows.iter().any(|os| {
                                            os.name == s.name
                                                && os.positions.contains(i)
                                                && validator.element_subsumes(schema, os.decl, g)
                                        })
                                    })
                                }),
                            ProcessContents::Strict => validator
                                .lookup_element(s.name.0, s.name.1)
                                .is_none_or(|g| {
                                    covering.iter().any(|other| {
                                        other.shadows.iter().any(|os| {
                                            os.name == s.name
                                                && os.positions.contains(i)
                                                && validator.element_subsumes(schema, os.decl, g)
                                        })
                                    })
                                }),
                        };
                        if !subsumed {
                            return false;
                        }
                    }
                }
                true
            }) {
                return false;
            }
        }
        true
    }
}

impl XsdValidator {
    fn element_type_restricts(&self, base: &ElementDecl, child: &ElementDecl) -> bool {
        self.type_derives_from(
            &child.type_ref,
            &base.type_ref,
            None,
            SubstitutionCheck::ElementRestriction,
        )
    }

    /// Structures §3.4.6.4, default binding subsumption clauses 4.1–4.6.
    fn element_subsumes(&self, schema: &Document, base: &ElementDecl, child: &ElementDecl) -> bool {
        if std::sync::Arc::ptr_eq(&base.origin, &child.origin) {
            return true;
        }
        if (!base.nillable && child.nillable)
            || (base.block_extension && !child.block_extension)
            || (base.block_restriction && !child.block_restriction)
            || (base.block_substitution && !child.block_substitution)
            || !super::attribution::same_type_table(base, child)
            || !self.element_type_restricts(base, child)
        {
            return false;
        }
        if let Some(fixed) = base.value_constraint.as_deref().filter(|v| v.is_fixed) {
            if !child.value_constraint.as_deref().is_some_and(|value| {
                value.is_fixed
                    && self.same_constraint_value(
                        schema,
                        &base.type_ref,
                        fixed,
                        &child.type_ref,
                        value,
                    )
            }) {
                return false;
            }
        }
        // check_components rejects duplicate definitions and unresolved
        // or wrong-kind references. Each expanded name therefore denotes
        // one component, including references and cloned model groups.
        fn identity(usage: &IdentityUse) -> &QNameKey {
            match usage {
                IdentityUse::Definition(c) => &c.name,
                IdentityUse::Reference(name, _) => name,
            }
        }
        if !base.identity_constraints.is_empty() {
            let kept: HashSet<_> = child.identity_constraints.iter().map(identity).collect();
            return base
                .identity_constraints
                .iter()
                .all(|c| kept.contains(identity(c)));
        }
        true
    }

    /// Run after blocked and abstract substitutions have been resolved.
    pub(super) fn check_particle_restriction(
        &self,
        schema: &Document,
        ct: &ComplexTypeDef,
        parent: &ComplexTypeDef,
    ) -> XmlResult<()> {
        // The empty word is checked separately during cache construction.
        if ct.explicit_simple_content
            || ct.derived_by_extension != Some(false)
            || matches!(ct.content, ContentModel::Empty)
        {
            return Ok(());
        }
        let Some(cache) = self.cached_type(parent) else {
            return Ok(());
        };
        let Some(derived) = Projection::model(self, &ct.content) else {
            return Ok(());
        };
        let base = if let Some(list) = &cache.effective_particles {
            let mut merged = Projection::group(
                self,
                list.segments().iter(),
                false,
                cache.all_min.unwrap_or(1),
                MaxOccurs::Bounded(1),
            );
            if cache.all_min.is_some() {
                if let Some(all) = &mut merged {
                    all.unordered();
                }
            }
            merged
        } else if matches!(parent.content, ContentModel::SimpleContent(_))
            && cache.content_kind == ContentKind::Mixed
        {
            // A compositor-free extension of anyType inherits its wildcard.
            Projection::model(self, &ContentModel::Any)
        } else {
            Projection::model(self, &parent.content)
        };
        let base = base.filter(|b| b.includes_shape(&derived)).ok_or_else(|| {
            XmlError::validation(
                "Complex content restriction widens particle names, order or occurrences",
            )
        })?;
        if !base.includes_bindings(self, schema, &derived) {
            return Err(XmlError::validation(
                "Complex content restriction weakens an element or wildcard binding",
            ));
        }
        Ok(())
    }
}
