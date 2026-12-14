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

#[derive(Clone, Copy, Default)]
struct Range {
    min: u128,
    max: u128,
}

impl Range {
    const ONE: Self = Self { min: 1, max: 1 };

    fn merge(&mut self, other: Self, choice: bool) {
        if choice {
            self.min = self.min.min(other.min);
            self.max = self.max.max(other.max);
        } else {
            self.min = self.min.saturating_add(other.min);
            self.max = self.max.saturating_add(other.max);
        }
    }

    fn repeat(&mut self, min: u64, max: MaxOccurs) {
        self.min = self.min.saturating_mul(min.into());
        // Saturation is monotone. An overflow can hide a difference but
        // cannot reverse the order of two counts. Zero times infinity is zero.
        self.max = self.max.saturating_mul(match max {
            MaxOccurs::Bounded(n) => n.into(),
            MaxOccurs::Unbounded => u128::MAX,
        });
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
/// gaps inside a repeated group need not be reachable. For a contiguous
/// run, check every change of coverage without unrolling occurrences.
#[derive(Clone, Copy, Default)]
struct Positions {
    first: u128,
    last: u128,
    sparse: bool,
    // At first, can a different prefix bypass this term entirely?
    conditional: bool,
}

impl Positions {
    fn contains(self, index: u128) -> bool {
        self.first <= index && index <= self.last
    }

    fn reaches(self, index: u128) -> bool {
        if self.sparse {
            index == self.first || index == self.last
        } else {
            self.contains(index)
        }
    }

    fn check(self, ends: impl Iterator<Item = u128>, mut test: impl FnMut(u128) -> bool) -> bool {
        if !test(self.first) {
            return false;
        }
        if self.first == self.last {
            return true;
        }
        if self.sparse {
            return test(self.last);
        }
        // New base candidates can only help. Recheck when one expires.
        ends.filter(|&end| self.first <= end && end < self.last)
            .all(|end| test(end + 1))
    }
}

struct Wildcard<'a> {
    ns: &'a NamespaceConstraint,
    mode: &'a ProcessContents,
    positions: Positions,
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
                result.names.insert(
                    (d.namespace.as_deref(), &d.name),
                    Elements {
                        count: Range::ONE,
                        bindings: vec![(Positions::default(), d)],
                    },
                );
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
            let width = term.total.max;
            let shift = match max {
                MaxOccurs::Bounded(n) => width.saturating_mul(u128::from(n - 1)),
                MaxOccurs::Unbounded => u128::MAX,
            };
            for pos in term.positions() {
                pos.last = pos.last.saturating_add(shift);
                pos.sparse |= width > 1;
            }
        }
        if min == 0 {
            for pos in term.positions() {
                pos.conditional |= pos.first != 0;
            }
        }
        term.total.repeat(min, max);
        for range in term.names.values_mut() {
            range.count.repeat(min, max);
        }
        Some(term)
    }

    fn positions(&mut self) -> impl Iterator<Item = &mut Positions> + use<'_, 'a> {
        self.names
            .values_mut()
            .flat_map(|items| items.bindings.iter_mut().map(|(pos, _)| pos))
            .chain(self.wildcards.iter_mut().map(|wc| &mut wc.positions))
    }

    fn unordered(&mut self) {
        self.allow_reordering();
        let last = match self.total.max {
            u128::MAX => u128::MAX,
            n => n.saturating_sub(1),
        };
        for pos in self.positions() {
            *pos = Positions {
                first: 0,
                last,
                sparse: true,
                conditional: false,
            };
        }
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
                    }],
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
            if !choice && result.total.max != 0 {
                for pos in child.positions() {
                    pos.first = pos.first.saturating_add(result.total.min);
                    pos.last = pos.last.saturating_add(result.total.max);
                    if result.total.min != result.total.max {
                        pos.sparse = true;
                        pos.conditional |= pos.first != 0;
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
            // All first terms compete, but later terms in different
            // alternatives can follow different prefixes.
            if branches > 1 {
                for pos in result.positions() {
                    pos.conditional |= pos.first != 0;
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
                },
                wildcards: vec![Wildcard {
                    ns: &NamespaceConstraint::Any,
                    mode: &ProcessContents::Lax,
                    positions: Positions {
                        first: 0,
                        last: u128::MAX,
                        ..Positions::default()
                    },
                }],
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
                let ends = base
                    .iter()
                    .map(|(p, _)| p.last)
                    .chain(self.wildcards.iter().map(|wc| wc.positions.last));
                if !positions.check(ends, |i| {
                    base.iter()
                        .any(|(p, d)| p.contains(i) && validator.element_subsumes(schema, d, child))
                        || self.wildcards.iter().any(|wc| {
                            wc.positions.contains(i)
                                && wildcard_allows_namespace(wc.ns, name.0)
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
            let ends = self.wildcards.iter().map(|b| b.positions.last);
            if !wc.positions.check(ends, |i| {
                namespace_subset(
                    wc.ns,
                    self.wildcards
                        .iter()
                        .filter(|b| b.positions.contains(i) && mode_subsumes(b.mode, wc.mode))
                        .map(|b| b.ns),
                )
            }) {
                return false;
            }
        }
        self.wildcards.is_empty() || self.preserves_competitors(validator, schema, derived)
    }

    // An explicit element takes precedence over a competing wildcard.
    // Where its prefix is known, compare that declaration even when
    // some wildcard would otherwise have supplied a weaker binding.
    fn preserves_competitors(
        &self,
        validator: &XsdValidator,
        schema: &Document,
        derived: &Self,
    ) -> bool {
        for (&name, base) in &self.names {
            let children = derived.bindings(name);
            for &(pos, decl) in &base.bindings {
                if pos.conditional || pos.first == u128::MAX {
                    continue;
                }
                if children.iter().any(|(p, d)| {
                    p.reaches(pos.first) && !validator.element_subsumes(schema, decl, d)
                }) {
                    return false;
                }
                if children.iter().any(|(p, _)| p.contains(pos.first)) {
                    continue;
                }
                // Dropping the explicit term exposes its name to the
                // wildcard. Non-skip modes can still bind a global.
                for wc in &derived.wildcards {
                    if wc.positions.reaches(pos.first)
                        && wildcard_allows_namespace(wc.ns, name.0)
                        && (*wc.mode == ProcessContents::Skip
                            || !validator
                                .lookup_element(name.0, name.1)
                                .is_some_and(|d| validator.element_subsumes(schema, decl, d)))
                    {
                        return false;
                    }
                }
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
