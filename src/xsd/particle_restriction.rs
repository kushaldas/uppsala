//! Necessary conditions for complex content restriction (Structures
//! §3.4.6.4). Project each language onto its total length and the count
//! of each expanded name. A wider projection proves non-containment.
//! Equal projections alone do not prove inclusion of arbitrary languages.

use super::types::*;
use super::wildcard::wildcard_allows_namespace;
use super::XsdValidator;
use crate::{XmlError, XmlResult};
use std::collections::HashMap;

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

#[derive(Default)]
struct Projection<'a> {
    total: Range,
    order: Order<'a>,
    names: HashMap<Name<'a>, Range>,
    wildcards: Vec<&'a NamespaceConstraint>,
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
                result
                    .names
                    .insert((d.namespace.as_deref(), &d.name), Range::ONE);
            }
        }
        if result.names.len() > 1 {
            for range in result.names.values_mut() {
                range.min = 0;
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
        }
        term.total.repeat(min, max);
        for range in term.names.values_mut() {
            range.repeat(min, max);
        }
        Some(term)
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
                    ..
                } => Some(Self {
                    total: Range::ONE,
                    wildcards: vec![namespace_constraint],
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
            let Some(child) = Self::repeat(term, p.min_occurs, p.max_occurs) else {
                if choice {
                    continue;
                }
                return Self::repeat(None, min, max);
            };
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
                result
                    .names
                    .entry(name)
                    .and_modify(|r| r.merge(range, choice))
                    .or_insert(range);
            }
        }
        if choice {
            if branches == 0 {
                return Self::repeat(None, min, max);
            }
            for (name, n) in appearances {
                if n < branches {
                    result.names.get_mut(&name).unwrap().min = 0;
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
                all.allow_reordering();
                Some(all)
            }
            ContentModel::Empty | ContentModel::SimpleContent(_) => Some(Self::default()),
            ContentModel::Any => Some(Self {
                total: Range {
                    min: 0,
                    max: u128::MAX,
                },
                wildcards: vec![&NamespaceConstraint::Any],
                order: Order::Unknown,
                ..Self::default()
            }),
        }
    }

    fn includes(&self, derived: &Self) -> bool {
        self.total.includes(derived.total)
            && self.order.includes(&derived.order)
            && self.names.iter().all(|(name, range)| {
                derived.names.get(name).copied().unwrap_or_default().min >= range.min
            })
            && derived.names.iter().all(|(name, range)| {
                self.names
                    .get(name)
                    .is_some_and(|base| range.max <= base.max)
                    || self
                        .wildcards
                        .iter()
                        .any(|wc| wildcard_allows_namespace(wc, name.0))
            })
            && derived
                .wildcards
                .iter()
                .all(|ns| super::wildcard::namespace_subset(ns, self.wildcards.iter().copied()))
    }
}

impl XsdValidator {
    /// Run after blocked and abstract substitutions have been resolved.
    pub(super) fn check_particle_restriction(
        &self,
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
                    all.allow_reordering();
                }
            }
            merged
        } else if matches!(parent.content, ContentModel::SimpleContent(_))
            && cache.content_kind == ContentKind::Mixed
        {
            // A compositor-free extension of anyType inherits its wildcard.
            return Ok(());
        } else {
            Projection::model(self, &parent.content)
        };
        if !base.is_some_and(|b| b.includes(&derived)) {
            return Err(XmlError::validation(
                "Complex content restriction widens particle names, order or occurrences",
            ));
        }
        Ok(())
    }
}
