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
    complement: Option<&'a NamespaceConstraint>,
}

impl<'a> Competitors<'a> {
    fn add_wildcard(&mut self, ns: &'a NamespaceConstraint) -> XmlResult<()> {
        // Two complements of finite namespace sets always intersect.
        let overlap = if let Some(names) = finite_namespaces(ns) {
            names.into_iter().any(|name| {
                self.complement
                    .is_some_and(|c| wildcard_allows_namespace(c, name.as_deref()))
                    || !self.finite.insert(name)
            })
        } else {
            self.complement.replace(ns).is_some()
                || self
                    .finite
                    .iter()
                    .any(|n| wildcard_allows_namespace(ns, n.as_deref()))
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

impl XsdValidator {
    /// Check competing starts, substitution members and adjacent variable
    /// occurrence ranges. General follow sets across repeated nested
    /// groups are not computed here.
    pub(super) fn check_model(&self, model: &ContentModel) -> XmlResult<()> {
        let first = match model {
            ContentModel::Sequence(ps, ..) => (ps, true),
            ContentModel::Choice(ps, ..) | ContentModel::All(ps, _) => (ps, false),
            _ => return Ok(()),
        };
        self.check_particles(first.0.iter(), first.1)
    }

    /// The top level may span multiple inherited particle segments.
    pub(super) fn check_particles<'a>(
        &'a self,
        particles: impl Iterator<Item = &'a Particle>,
        sequence: bool,
    ) -> XmlResult<()> {
        let mut declarations = HashMap::new();
        let mut groups = Vec::new();
        let mut starts = Vec::new();
        let mut check = |particles: &mut dyn Iterator<Item = &'a Particle>,
                         sequence: bool,
                         groups: &mut Vec<(&'a [Particle], bool)>|
         -> XmlResult<()> {
            let mut active = Competitors::default();
            for p in particles {
                let repeats = sequence
                    && p.min_occurs > 0
                    && !matches!(p.max_occurs, MaxOccurs::Bounded(max) if max == p.min_occurs)
                    && matches!(p.kind, ParticleKind::Element(_) | ParticleKind::Any { .. });
                // A required term closes the preceding optional run.
                // If this term can repeat beyond its minimum it may in
                // turn compete with the following particle.
                let mut next = Competitors::default();
                match &p.kind {
                    ParticleKind::Sequence(ps) => groups.push((ps, true)),
                    ParticleKind::Choice(ps) => groups.push((ps, false)),
                    _ => {}
                }
                starts.clear();
                first_terms(p, &mut starts);
                for term in &starts {
                    match &term.kind {
                        ParticleKind::Element(local) => {
                            let head = if local.is_ref {
                                self.elements
                                    .get_key_value(&(local.namespace.clone(), local.name.clone()))
                            } else {
                                None
                            };
                            let members =
                                head.and_then(|(name, _)| self.substitution_groups.get(name));
                            let decl = head.map_or(local, |(_, d)| d);
                            for d in std::iter::once(decl).chain(
                                members
                                    .into_iter()
                                    .flatten()
                                    .map(|name| &self.elements[name]),
                            ) {
                                let name = (&d.namespace, d.name.as_str());
                                if !active.elements.insert(name) {
                                    return Err(XmlError::validation(format!(
                                        "Competing particles for element '{}'",
                                        d.name
                                    )));
                                }
                                if repeats {
                                    next.elements.insert(name);
                                }
                                // Repeated references to one global declaration
                                // denote a single declaration, even with an inline type.
                                let prior = *declarations.entry(name).or_insert(d);
                                if !std::sync::Arc::ptr_eq(&prior.origin, &d.origin)
                                    && !same_named_type(&prior.type_ref, &d.type_ref)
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
                            active.add_wildcard(namespace_constraint)?;
                            if repeats {
                                next.add_wildcard(namespace_constraint)?;
                            }
                        }
                        _ => unreachable!("first terms are elements or wildcards"),
                    }
                }
                if sequence && !Self::particle_is_nullable(p) {
                    active = next;
                }
            }
            Ok(())
        };
        check(&mut particles.into_iter(), sequence, &mut groups)?;
        while let Some((ps, ordered)) = groups.pop() {
            check(&mut ps.iter(), ordered, &mut groups)?;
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
