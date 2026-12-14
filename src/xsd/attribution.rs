//! Model group constraints from XSD 1.1 Part 1 §§3.8.6.3–4.
//!
//! Element consistency applies across nested groups. Competition depends on
//! position. For example, two required, single occurrences of x in sequence
//! are deterministic, while two alternatives named x compete.

use std::collections::{HashMap, HashSet};

use super::types::*;
use super::wildcard::{finite_namespaces, wildcard_allows_namespace};
use crate::error::{XmlError, XmlResult};

/// Direct competitors at one position. Element and wildcard particles are
/// separate because §3.8.6.4 expressly permits competition across the two.
#[derive(Default)]
struct Competitors<'a> {
    elements: HashSet<(&'a Option<String>, &'a str)>,
    finite: HashSet<Option<String>>,
    complements: Vec<&'a NamespaceConstraint>,
}

impl<'a> Competitors<'a> {
    fn add_wildcard(&mut self, ns: &'a NamespaceConstraint, competing: bool) -> XmlResult<()> {
        // Two complements of finite namespace sets always intersect.
        let overlap = if let Some(names) = finite_namespaces(ns) {
            names.into_iter().any(|name| {
                let covered = competing
                    && self
                        .complements
                        .iter()
                        .any(|c| wildcard_allows_namespace(c, name.as_deref()));
                covered || (!self.finite.insert(name) && competing)
            })
        } else {
            self.complements.push(ns);
            competing
                && (self.complements.len() > 1
                    || self
                        .finite
                        .iter()
                        .any(|n| wildcard_allows_namespace(ns, n.as_deref())))
        };
        if overlap {
            return Err(XmlError::validation("Competing wildcard particles"));
        }
        Ok(())
    }
}

/// §3.8.6.4 applies at the parent's position, even when the first
/// eligible terms are hidden inside nested groups. In a sequence only
/// a nullable prefix may be bypassed.
pub(super) fn first_terms<'a>(p: &'a Particle, out: &mut Vec<&'a Particle>) {
    if matches!(p.max_occurs, MaxOccurs::Bounded(0)) {
        return;
    }
    match &p.kind {
        ParticleKind::Sequence(ps) | ParticleKind::Choice(ps) => {
            for child in ps {
                first_terms(child, out);
                if matches!(p.kind, ParticleKind::Sequence(_))
                    && !XsdValidator::particle_is_nullable(child)
                {
                    break;
                }
            }
        }
        _ => out.push(p),
    }
}

/// Positions that can still consume a child when the enclosing sequence
/// can advance. A sequence can only finish before a nullable suffix.
fn trailing_terms<'a>(p: &'a Particle, optional_start: bool, out: &mut Vec<&'a Particle>) {
    if matches!(p.max_occurs, MaxOccurs::Bounded(0)) {
        return;
    }
    let optional_start =
        optional_start || !matches!(p.max_occurs, MaxOccurs::Bounded(max) if max == p.min_occurs);
    if let ParticleKind::Choice(ps) = &p.kind {
        // §3.8.4.1.2. An empty alternative makes every branch's start
        // reachable at the exit, even with fixed occurrence bounds. Pass
        // this down so nested choices don't collect the same starts again.
        let optional_start = optional_start || XsdValidator::choice_is_nullable(ps);
        for child in ps {
            trailing_terms(child, optional_start, out);
        }
        return;
    }
    if optional_start {
        first_terms(p, out);
    }
    if let ParticleKind::Sequence(ps) = &p.kind {
        for child in ps.iter().rev() {
            trailing_terms(child, false, out);
            if !XsdValidator::particle_is_nullable(child) {
                break;
            }
        }
    }
}

impl XsdValidator {
    /// Check both sibling positions and transitions to another repetition.
    pub(super) fn check_model(&self, model: &ContentModel) -> XmlResult<()> {
        let (particles, sequence, max) = match model {
            ContentModel::Sequence(ps, _, max) => (ps, true, *max),
            ContentModel::Choice(ps, _, max) => (ps, false, *max),
            ContentModel::All(ps, _) => (ps, false, MaxOccurs::Bounded(1)),
            _ => return Ok(()),
        };
        self.check_particles(particles.iter(), sequence, max)
    }

    /// The top level may span multiple inherited particle segments.
    pub(super) fn check_particles<'a>(
        &'a self,
        particles: impl Iterator<Item = &'a Particle>,
        sequence: bool,
        max: MaxOccurs,
    ) -> XmlResult<()> {
        let mut declarations = HashMap::new();
        let mut groups = Vec::new();
        let mut starts = Vec::new();
        let mut add_terms = |active: &mut Competitors<'a>,
                             terms: &[&'a Particle],
                             competing: bool|
         -> XmlResult<()> {
            for term in terms {
                match &term.kind {
                    ParticleKind::Element(local) => {
                        let head = if local.is_ref {
                            self.elements
                                .get_key_value(&(local.namespace.clone(), local.name.clone()))
                        } else {
                            None
                        };
                        let members = head.and_then(|(name, _)| self.substitution_groups.get(name));
                        let decl = head.map_or(local, |(_, d)| d);
                        for d in std::iter::once(decl).chain(
                            members
                                .into_iter()
                                .flatten()
                                .map(|name| &self.elements[name]),
                        ) {
                            let name = (&d.namespace, d.name.as_str());
                            if !active.elements.insert(name) && competing {
                                return Err(XmlError::validation(format!(
                                    "Competing particles for element '{}'",
                                    d.name
                                )));
                            }
                            // Repeated references to one global declaration
                            // denote a single declaration, even with an inline type.
                            let prior = *declarations.entry(name).or_insert(d);
                            if !std::sync::Arc::ptr_eq(&prior.origin, &d.origin)
                                && (!same_named_type(&prior.type_ref, &d.type_ref)
                                    || !same_type_table(prior, d))
                            {
                                return Err(XmlError::validation(format!(
                                    "Inconsistent types for element '{}'",
                                    d.name
                                )));
                            }
                        }
                    }
                    ParticleKind::Any {
                        namespace_constraint,
                        ..
                    } => {
                        active.add_wildcard(namespace_constraint, competing)?;
                    }
                    _ => unreachable!("first terms are elements or wildcards"),
                }
            }
            Ok(())
        };
        let mut check = |particles: &mut dyn Iterator<Item = &'a Particle>,
                         sequence: bool,
                         max: MaxOccurs,
                         groups: &mut Vec<(&'a [Particle], bool, MaxOccurs)>|
         -> XmlResult<()> {
            let mut active = Competitors::default();
            let repeated = !matches!(max, MaxOccurs::Bounded(0 | 1));
            let mut prefix = repeated;
            let mut first = Vec::new();
            let mut last = Vec::new();
            for p in particles {
                match &p.kind {
                    ParticleKind::Sequence(ps) => groups.push((ps, true, p.max_occurs)),
                    ParticleKind::Choice(ps) => groups.push((ps, false, p.max_occurs)),
                    _ => {}
                }
                starts.clear();
                first_terms(p, &mut starts);
                add_terms(&mut active, &starts, true)?;
                if prefix {
                    first.extend_from_slice(&starts);
                }
                if sequence || repeated {
                    if sequence && !Self::particle_is_nullable(p) {
                        active = Competitors::default();
                        prefix = false;
                        last.clear();
                    }
                    // End positions from different branches need not compete
                    // with one another. Keep their union for the next sibling.
                    starts.clear();
                    trailing_terms(p, false, &mut starts);
                    if sequence {
                        add_terms(&mut active, &starts, false)?;
                    }
                    if repeated {
                        last.extend_from_slice(&starts);
                    }
                }
            }
            if !last.is_empty() {
                // A term can finish one repetition and start the next.
                // Two partitions using that same particle do not violate
                // UPA. Distinct starts were checked against one another above.
                let initial: HashSet<_> = first.iter().map(|&p| std::ptr::from_ref(p)).collect();
                last.retain(|&p| !initial.contains(&std::ptr::from_ref(p)));
                let mut boundary = Competitors::default();
                add_terms(&mut boundary, &last, false)?;
                add_terms(&mut boundary, &first, true)?;
            }
            Ok(())
        };
        check(&mut particles.into_iter(), sequence, max, &mut groups)?;
        while let Some((ps, ordered, max)) = groups.pop() {
            check(&mut ps.iter(), ordered, max, &mut groups)?;
        }
        Ok(())
    }
}

fn same_named_type(a: &TypeRef, b: &TypeRef) -> bool {
    match (a, b) {
        (TypeRef::BuiltIn(a), TypeRef::BuiltIn(b)) => a == b,
        (TypeRef::Named(ns, a), TypeRef::Named(other, b)) => ns == other && a == b,
        _ => false,
    }
}

/// Section 3.8.6.3 compares the tested alternatives in order and the
/// effective default, which may be implicit in the declared type.
pub(super) fn same_type_table(a: &ElementDecl, b: &ElementDecl) -> bool {
    fn table(d: &ElementDecl) -> (&[TypeAlternative], &TypeRef) {
        match d.alternatives.split_last() {
            Some((last, rest)) if last.test.is_none() => (rest, &last.ty),
            _ => (&d.alternatives, &d.type_ref),
        }
    }
    if a.alternatives.is_empty() || b.alternatives.is_empty() {
        return a.alternatives.is_empty() && b.alternatives.is_empty();
    }
    let (left, default_a) = table(a);
    let (right, default_b) = table(b);
    left.len() == right.len()
        && same_named_type(default_a, default_b)
        && left.iter().zip(right).all(|(x, y)| {
            same_named_type(&x.ty, &y.ty)
                && matches!((&x.test, &y.test), (Some(xt),Some(yt)) if xt.same_expression(yt))
        })
}
