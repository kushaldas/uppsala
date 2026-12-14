//! Wildcard namespace constraint operations.
//!
//! Provides functions for checking namespace membership against wildcard
//! constraints, computing the intersection and union of namespace constraints.
//!
//! These are used by `AttributeWildcard` methods
//! and by element wildcard validation in the validation module.

use super::types::{NamespaceConstraint, ProcessContents};

/// Check if a namespace URI matches a wildcard namespace constraint.
///
/// Works for both attribute and element wildcards. Returns `true` if the
/// given namespace (or absence thereof) is allowed by the constraint.
pub(crate) fn wildcard_allows_namespace(
    constraint: &NamespaceConstraint,
    ns: Option<&str>,
) -> bool {
    match constraint {
        NamespaceConstraint::Any => true,
        NamespaceConstraint::Other(target_ns) => {
            match ns {
                None => false, // ##other excludes no-namespace
                Some(uri) => match target_ns {
                    Some(tns) => uri != tns,
                    None => true,
                },
            }
        }
        NamespaceConstraint::Local => ns.is_none(),
        NamespaceConstraint::TargetNamespace(target_ns) => ns == target_ns.as_deref(),
        NamespaceConstraint::List(uris) => match ns {
            None => uris.iter().any(|u| u == "##local"),
            Some(uri) => uris.iter().any(|u| u == uri),
        },
        NamespaceConstraint::NotLocal => ns.is_some(),
        NamespaceConstraint::Not(excluded) => {
            matches!(ns, Some(uri) if !excluded.iter().any(|u| u == uri))
        }
        NamespaceConstraint::AnyExcept(excluded) => match ns {
            None => true,
            Some(uri) => !excluded.iter().any(|u| u == uri),
        },
    }
}

/// §3.4.6.4 clauses 1–3, also used by attribute wildcards.
pub(super) fn mode_subsumes(base: &ProcessContents, derived: &ProcessContents) -> bool {
    use ProcessContents::{Lax, Skip, Strict};
    matches!(
        (base, derived),
        (Skip, _) | (Lax, Lax | Strict) | (Strict, Strict)
    )
}

/// A base extension accepts a union of constraints. For a finite
/// restriction test every name. For a cofinite one the base must have a
/// cofinite arm, and only its exclusions and the absent namespace need
/// individual checks against the other arms (§3.10.6).
pub(super) fn restricts(
    derived: &super::types::AttributeWildcard,
    base: &super::types::EffectiveWildcard,
) -> bool {
    if !mode_subsumes(&base.process_contents, &derived.process_contents) {
        return false;
    }
    namespace_subset(
        &derived.namespace_constraint,
        base.constraints.segments().iter(),
    )
}

pub(super) fn namespace_subset<'a>(
    ns: &NamespaceConstraint,
    base: impl Iterator<Item = &'a NamespaceConstraint> + Clone,
) -> bool {
    let allows = |name: Option<&str>| {
        base.clone()
            .any(|part| wildcard_allows_namespace(part, name))
    };
    if let Some(names) = finite_namespaces(ns) {
        return names.iter().all(|n| allows(n.as_deref()));
    }
    if wildcard_allows_namespace(ns, None) && !allows(None) {
        return false;
    }
    let covered = |uri: &String| !wildcard_allows_namespace(ns, Some(uri)) || allows(Some(uri));
    for part in base.clone() {
        match part {
            NamespaceConstraint::Any | NamespaceConstraint::NotLocal => return true,
            NamespaceConstraint::Other(excluded) => return excluded.as_ref().is_none_or(covered),
            NamespaceConstraint::Not(excluded) | NamespaceConstraint::AnyExcept(excluded) => {
                return excluded.iter().all(covered)
            }
            _ => {}
        }
    }
    false
}

/// Compute the intersection of two namespace constraints.
///
/// Returns `None` if the intersection is empty (no namespace allowed by both).
/// Used when merging attribute groups that both define wildcards — the result
/// only allows namespaces permitted by both wildcards.
pub(super) fn intersect_namespace_constraints(
    a: &NamespaceConstraint,
    b: &NamespaceConstraint,
) -> Option<NamespaceConstraint> {
    if let Some(finite) = finite_namespaces(a) {
        return intersection_from_finite(finite, b);
    }
    if let Some(finite) = finite_namespaces(b) {
        return intersection_from_finite(finite, a);
    }

    match (a, b) {
        // Any intersected with anything is that thing
        (NamespaceConstraint::Any, other) | (other, NamespaceConstraint::Any) => {
            Some(other.clone())
        }
        (NamespaceConstraint::Other(a), NamespaceConstraint::Other(b)) => {
            Some(excluding_namespaces([a.as_ref(), b.as_ref()]))
        }
        (NamespaceConstraint::Other(excluded), NamespaceConstraint::Not(other_excluded))
        | (NamespaceConstraint::Not(other_excluded), NamespaceConstraint::Other(excluded)) => {
            let mut excluded_uris = other_excluded.clone();
            if let Some(uri) = excluded {
                push_unique(&mut excluded_uris, uri.clone());
            }
            Some(not_constraint(excluded_uris))
        }
        (NamespaceConstraint::Other(excluded), NamespaceConstraint::NotLocal)
        | (NamespaceConstraint::NotLocal, NamespaceConstraint::Other(excluded)) => {
            Some(NamespaceConstraint::Other(excluded.clone()))
        }
        (NamespaceConstraint::Other(excluded), NamespaceConstraint::AnyExcept(other_excluded))
        | (NamespaceConstraint::AnyExcept(other_excluded), NamespaceConstraint::Other(excluded)) => {
            let mut excluded_uris = other_excluded.clone();
            if let Some(uri) = excluded {
                push_unique(&mut excluded_uris, uri.clone());
            }
            Some(not_constraint(excluded_uris))
        }
        (NamespaceConstraint::Not(a), NamespaceConstraint::Not(b)) => {
            let mut excluded = a.clone();
            for uri in b {
                push_unique(&mut excluded, uri.clone());
            }
            Some(not_constraint(excluded))
        }
        (NamespaceConstraint::Not(excluded), NamespaceConstraint::AnyExcept(other_excluded))
        | (NamespaceConstraint::AnyExcept(other_excluded), NamespaceConstraint::Not(excluded)) => {
            let mut excluded_uris = excluded.clone();
            for uri in other_excluded {
                push_unique(&mut excluded_uris, uri.clone());
            }
            Some(not_constraint(excluded_uris))
        }
        (NamespaceConstraint::Not(excluded), NamespaceConstraint::NotLocal)
        | (NamespaceConstraint::NotLocal, NamespaceConstraint::Not(excluded)) => {
            Some(not_constraint(excluded.clone()))
        }
        (NamespaceConstraint::NotLocal, NamespaceConstraint::AnyExcept(excluded))
        | (NamespaceConstraint::AnyExcept(excluded), NamespaceConstraint::NotLocal) => {
            Some(not_constraint(excluded.clone()))
        }
        (NamespaceConstraint::AnyExcept(a), NamespaceConstraint::AnyExcept(b)) => {
            let mut excluded = a.clone();
            for uri in b {
                push_unique(&mut excluded, uri.clone());
            }
            Some(any_except_constraint(excluded))
        }
        (NamespaceConstraint::NotLocal, NamespaceConstraint::NotLocal) => {
            Some(NamespaceConstraint::NotLocal)
        }
        _ => None,
    }
}

pub(super) fn finite_namespaces(constraint: &NamespaceConstraint) -> Option<Vec<Option<String>>> {
    match constraint {
        NamespaceConstraint::Local => Some(vec![None]),
        NamespaceConstraint::TargetNamespace(ns) => Some(vec![ns.clone()]),
        NamespaceConstraint::List(uris) => {
            let mut result = Vec::new();
            for uri in uris {
                let ns = if uri == "##local" {
                    None
                } else {
                    Some(uri.clone())
                };
                if !result.contains(&ns) {
                    result.push(ns);
                }
            }
            Some(result)
        }
        _ => None,
    }
}

fn intersection_from_finite(
    finite: Vec<Option<String>>,
    other: &NamespaceConstraint,
) -> Option<NamespaceConstraint> {
    let kept: Vec<Option<String>> = finite
        .into_iter()
        .filter(|ns| wildcard_allows_namespace(other, ns.as_deref()))
        .collect();
    constraint_from_finite(kept)
}

fn constraint_from_finite(values: Vec<Option<String>>) -> Option<NamespaceConstraint> {
    // Sort + dedup so the result is deterministic and duplicate-free regardless
    // of input ordering. Plain `dedup` only removes *adjacent* duplicates, so a
    // non-adjacent repeat (e.g. `[a, b, a]`) would otherwise slip through.
    let mut values = values;
    values.sort();
    values.dedup();
    match values.as_slice() {
        [] => None,
        [None] => Some(NamespaceConstraint::Local),
        // A single explicit URI is just the set `{uri}`. Represent it as a
        // one-element `List`, not `TargetNamespace`: the latter carries dedicated
        // `##targetNamespace` semantics that the union/intersection arms special-
        // case, so reusing it for an arbitrary singleton can skew wildcard merges.
        [Some(uri)] => Some(NamespaceConstraint::List(vec![uri.clone()])),
        _ => {
            let mut uris = Vec::new();
            for value in values {
                match value {
                    None => push_unique(&mut uris, "##local".to_string()),
                    Some(uri) => push_unique(&mut uris, uri),
                }
            }
            Some(NamespaceConstraint::List(uris))
        }
    }
}

fn excluding_namespaces<'a>(
    exclusions: impl IntoIterator<Item = Option<&'a String>>,
) -> NamespaceConstraint {
    let mut excluded = Vec::new();
    for uri in exclusions.into_iter().flatten() {
        push_unique(&mut excluded, uri.clone());
    }
    not_constraint(excluded)
}

fn not_constraint(excluded: Vec<String>) -> NamespaceConstraint {
    if excluded.is_empty() {
        NamespaceConstraint::NotLocal
    } else {
        NamespaceConstraint::Not(excluded)
    }
}

fn any_except_constraint(excluded: Vec<String>) -> NamespaceConstraint {
    let mut deduped = Vec::new();
    for uri in excluded {
        push_unique(&mut deduped, uri);
    }
    if deduped.is_empty() {
        NamespaceConstraint::Any
    } else {
        NamespaceConstraint::AnyExcept(deduped)
    }
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !values.contains(&value) {
        values.push(value);
    }
}

#[cfg(test)]
mod tests {
    use crate::xsd::types::{
        AttributeWildcard, EffectiveWildcard, NamespaceConstraint::*, ProcessContents,
    };

    #[test]
    fn extension_namespace_membership() {
        let wildcard = |namespace_constraint| AttributeWildcard {
            namespace_constraint,
            process_contents: ProcessContents::Skip,
        };
        let target = || Some("urn:t".to_owned());
        let local = || List(vec!["##local".into(), "urn:f".into()]);
        let excluded = || vec!["urn:t".into()];
        for (a, b, expected) in [
            (NotLocal, TargetNamespace(None), [true; 4]),
            (NotLocal, local(), [true; 4]),
            (
                NotLocal,
                TargetNamespace(target()),
                [false, true, true, true],
            ),
            (Other(target()), Local, [true, false, true, true]),
            (Other(target()), local(), [true, false, true, true]),
            (Other(target()), List(excluded()), [false, true, true, true]),
            (Not(excluded()), Local, [true, false, true, true]),
            (AnyExcept(excluded()), TargetNamespace(target()), [true; 4]),
            (Any, Other(target()), [true; 4]),
        ] {
            for (base, derived) in [(&a, &b), (&b, &a)] {
                let union = EffectiveWildcard::extend(
                    &EffectiveWildcard::from_wildcard(&wildcard(base.clone())),
                    &wildcard(derived.clone()),
                );
                let actual = [None, Some("urn:t"), Some("urn:f"), Some("urn:g")]
                    .map(|ns| union.allows_namespace(ns));
                assert_eq!(actual, expected, "{base:?} + {derived:?}");
            }
        }
    }
}
