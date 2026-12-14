//! Identity constraint evaluation for XSD validation.
//!
//! Implements xs:key, xs:unique, and xs:keyref identity constraints using
//! a restricted XPath subset for selector and field evaluation. Supports
//! `.//` descendant selectors, composite (multi-field) keys, QName
//! namespace-aware value comparison, and decimal normalization.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::builtins::{apply_whitespace_normalization, ValueContext};
use super::types::{
    BuiltInType, EffectiveAttrs, IdentityConstraint, IdentityConstraintKind, IdentityUse, QNameKey,
    ValueConstraint, XsdValidator,
};
use super::validation::SimpleValueKind;
use crate::dom::{Document, NodeId};
use crate::error::ValidationError;
use crate::namespace::build_resolver_for_node;

/// Keep the effective type, not a reconstruction based on the element's
/// name. Local declarations and xsi:type can give siblings different types.
pub(super) struct AssessedElement {
    pub(super) kind: Option<SimpleValueKind>,
    pub(super) nilled: bool,
    pub(super) nillable: bool,
    pub(super) skip_wildcard_attributes: bool,
    pub(super) supplied: Option<Box<ValueConstraint>>,
    pub(super) attributes: Option<Arc<EffectiveAttrs>>,
}

#[derive(Default)]
pub(super) struct IdentityScope {
    pub(super) elements: HashMap<NodeId, AssessedElement>,
    pub(super) tables: HashMap<NodeId, Tables>,
}

type Tables = HashMap<QNameKey, HashMap<Tuple, NodeId>>;
type Tuple = Vec<Vec<AtomicKey>>;

/// The primitive value space participates in equality. A singleton list
/// and its single item have the same representation (§3.11.4).
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) enum AtomicKey {
    Text(String),
    Decimal(String),
    Temporal(
        std::mem::Discriminant<BuiltInType>,
        super::builtins::TemporalInstant,
    ),
    Boolean(bool),
    Name(bool, Option<String>, String),
    Other(std::mem::Discriminant<BuiltInType>, String),
}

impl XsdValidator {
    /// Preserve the first successful member's value space, even for
    /// different members of one list. A union member may itself be a list.
    pub(super) fn typed_value(
        &self,
        doc: &Document,
        context: ValueContext<'_>,
        text: &str,
        kind: &SimpleValueKind,
    ) -> Option<Vec<AtomicKey>> {
        let SimpleValueKind {
            base,
            ws,
            item,
            union,
        } = kind;
        let normalized = apply_whitespace_normalization(text, ws);
        let ValueContext {
            node,
            fixed: supplied,
            ..
        } = context;
        if let Some(members) = union {
            let selected = |token: &str, context: ValueContext<'_>| {
                let ty = self.validate_union(token, members, doc, context, &mut Vec::new())?;
                let actual = self.simple_value_kind(ty, self.resolve_type(ty))?;
                self.typed_value(doc, context, token, &actual)
            };
            if item.is_none() {
                return selected(&normalized, context);
            }
            let mut keys = Vec::new();
            for (index, token) in normalized.split_ascii_whitespace().enumerate() {
                keys.extend(selected(
                    token,
                    ValueContext {
                        item: index,
                        ..context
                    },
                )?);
            }
            return Some(keys);
        }
        let atomic = |(index, token): (usize, &str)| {
            use BuiltInType::*;
            let ty = item.as_ref().unwrap_or(base);
            let other = |value| AtomicKey::Other(std::mem::discriminant(ty), value);
            Some(match ty {
                Decimal | Integer | Long | Int | Short | Byte | NonNegativeInteger
                | PositiveInteger | NonPositiveInteger | NegativeInteger | UnsignedLong
                | UnsignedInt | UnsignedShort | UnsignedByte => AtomicKey::Decimal(
                    idc_parse_decimal(token).unwrap_or_else(|| token.to_string()),
                ),
                Boolean => AtomicKey::Boolean(matches!(token, "true" | "1")),
                QName | NOTATION => {
                    let notation = matches!(ty, NOTATION);
                    if let Some(value) = supplied {
                        // Never borrow a missing schema binding from the instance.
                        let (ns, local) = value.qnames.get(index)?.as_ref()?;
                        return Some(AtomicKey::Name(notation, ns.clone(), local.clone()));
                    }
                    let resolver = build_resolver_for_node(doc, node);
                    let (ns, local) = match token.split_once(':') {
                        Some((prefix, local)) => (Some(resolver.resolve(prefix)?), local),
                        None => (resolver.resolve_default(), token),
                    };
                    AtomicKey::Name(notation, ns.map(|s| s.to_string()), local.to_string())
                }
                String | NormalizedString | Token | Language | Name | NCName | NMTOKEN | ID
                | IDREF | ENTITY | AnySimpleType => AtomicKey::Text(token.to_string()),
                DateTime | Date | Time | GYear | GYearMonth | GMonth | GMonthDay | GDay => {
                    match super::builtins::temporal_key(token, ty) {
                        Some(value) => AtomicKey::Temporal(std::mem::discriminant(ty), value),
                        None => other(token.to_string()),
                    }
                }
                Duration => {
                    other(super::datetime::duration_key(token).unwrap_or_else(|| token.to_string()))
                }
                HexBinary => other(token.to_ascii_uppercase()),
                Base64Binary => other(token.replace(' ', "")),
                Float | Double => {
                    let value = if matches!(ty, Float) {
                        token.parse::<f32>().map(f64::from)
                    } else {
                        token.parse::<f64>()
                    };
                    other(match value {
                        Ok(0.0) => "0".to_string(),
                        Ok(n) => n.to_string(),
                        Err(_) => token.to_string(),
                    })
                }
                _ => other(token.to_string()),
            })
        };
        Some(if item.is_some() {
            normalized
                .split(crate::parser::is_xml_whitespace)
                .filter(|s| !s.is_empty())
                .enumerate()
                .map(atomic)
                .collect::<Option<Vec<_>>>()?
        } else {
            vec![atomic((context.item, &normalized))?]
        })
    }

    /// Build the node table bottom-up (§3.11.5). Two children exposing
    /// different nodes for one key make that entry ambiguous. A local
    /// binding takes precedence over any inherited entries.
    pub(super) fn evaluate_identity_constraints(
        &self,
        doc: &Document,
        context: NodeId,
        constraints: &[IdentityUse],
        scope: &mut IdentityScope,
        errors: &mut Vec<ValidationError>,
    ) {
        let mut tables = Tables::new();
        let mut conflicts = HashMap::<QNameKey, HashSet<Tuple>>::new();
        for child in doc.children_iter(context) {
            let Some(child_tables) = scope.tables.remove(&child) else {
                continue;
            };
            if tables.is_empty() {
                tables = child_tables;
                continue;
            }
            for (name, inherited) in child_tables {
                let table = tables.entry(name.clone()).or_default();
                for (tuple, source) in inherited {
                    if table
                        .get(&tuple)
                        .is_some_and(|&existing| existing != source)
                    {
                        conflicts.entry(name.clone()).or_default().insert(tuple);
                    } else {
                        table.insert(tuple, source);
                    }
                }
            }
        }
        for (name, ambiguous) in conflicts {
            if let Some(table) = tables.get_mut(&name) {
                for key in ambiguous {
                    table.remove(&key);
                }
            }
        }

        // Every referenced key must be ready before evaluating keyrefs,
        // regardless of the declaration order in the schema.
        for keyref in [false, true] {
            for usage in constraints {
                // All references were resolved after composition. Looking up
                // the definition preserves its original XPath namespaces.
                let c = match usage {
                    IdentityUse::Definition(c) => c.as_ref(),
                    IdentityUse::Reference(name, _) => &self.identities[name],
                };
                if (c.kind == IdentityConstraintKind::KeyRef) != keyref {
                    continue;
                }
                let kind = match c.kind {
                    IdentityConstraintKind::Key => "Key",
                    IdentityConstraintKind::Unique => "Unique",
                    IdentityConstraintKind::KeyRef => "KeyRef",
                };
                let mut local = HashMap::new();
                for node in
                    idc_select_nodes(doc, scope, context, &c.selector, &c.selector_namespaces)
                {
                    let mut report = |msg: String| {
                        errors.push(ValidationError {
                            message: format!("{kind} '{}': {msg}", c.name.1),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        })
                    };
                    let tuple = match self.key_sequence(doc, scope, node, c) {
                        Ok(Some(row)) => row,
                        Ok(None) => continue,
                        Err(msg) => {
                            report(msg);
                            continue;
                        }
                    };
                    if let Some(refer) = &c.refer {
                        if !tables
                            .get(refer)
                            .is_some_and(|table| table.contains_key(&tuple))
                        {
                            report(format!(
                                "no matching key value {tuple:?} in referred constraint '{}'",
                                refer.1
                            ));
                        }
                    } else {
                        match local.entry(tuple) {
                            std::collections::hash_map::Entry::Occupied(e) => {
                                report(format!("duplicate value {:?}", e.key()));
                            }
                            std::collections::hash_map::Entry::Vacant(e) => {
                                e.insert(node);
                            }
                        }
                    }
                }
                if !local.is_empty() {
                    tables.entry(c.name.clone()).or_default().extend(local);
                }
            }
        }
        if !tables.is_empty() {
            scope.tables.insert(context, tables);
        }
    }

    fn key_sequence(
        &self,
        doc: &Document,
        scope: &IdentityScope,
        node: NodeId,
        c: &IdentityConstraint,
    ) -> Result<Option<Tuple>, String> {
        let mut tuple = Vec::new();
        for (field, ns) in c.fields.iter().zip(&c.field_namespaces) {
            let mut matches = HashSet::new();
            for path in field.split('|') {
                visit_path(doc, scope, node, path, ns, |item| {
                    if let Match::Attribute(owner, ns, name) = item {
                        // An optional reference only contributes a missing
                        // attribute if the use or its declaration supplies it.
                        if doc.get_attribute_exact(owner, ns, name).is_none()
                            && !scope.elements[&owner]
                                .attributes
                                .as_ref()
                                .and_then(|a| a.find_attr(ns, name))
                                .is_some_and(|a| {
                                    a.value_constraint.is_some()
                                        || a.is_ref
                                            && self
                                                .lookup_global_attr(ns, name)
                                                .is_some_and(|g| g.value_constraint.is_some())
                                })
                        {
                            return;
                        }
                    }
                    matches.insert(item);
                });
            }
            if matches.len() > 1 {
                return Err(format!(
                    "field '{field}' selects {} nodes (must select at most one)",
                    matches.len()
                ));
            }
            // Even after a missing field, later fields must satisfy the
            // cardinality and type rules in §3.11.4 clause 3.
            let Some(item) = matches.into_iter().next() else {
                continue;
            };
            let value = match item {
                Match::Element(owner) => {
                    let Some(element) = scope.elements.get(&owner) else {
                        continue;
                    };
                    let Some(kind) = &element.kind else {
                        return Err(format!("field '{field}' requires a simple value"));
                    };
                    if c.kind == IdentityConstraintKind::Key && element.nillable {
                        return Err(format!("field '{field}' selects a nillable element"));
                    }
                    if element.nilled {
                        continue;
                    }
                    if let Some(value) = element.supplied.as_deref() {
                        self.typed_value(
                            doc,
                            ValueContext {
                                node: owner,
                                fixed: Some(value),
                                item: 0,
                            },
                            &value.text,
                            kind,
                        )
                    } else {
                        self.typed_value(
                            doc,
                            ValueContext {
                                node: owner,
                                fixed: None,
                                item: 0,
                            },
                            &doc.text_content_deep(owner),
                            kind,
                        )
                    }
                }
                Match::Attribute(owner, ns, name) => {
                    let usage = scope.elements[&owner]
                        .attributes
                        .as_ref()
                        .and_then(|attrs| attrs.find_attr(ns, name));
                    let decl = usage
                        .filter(|a| !a.is_ref)
                        .or_else(|| self.lookup_global_attr(ns, name));
                    let explicit = doc.get_attribute_exact(owner, ns, name);
                    let supplied = usage
                        .and_then(|a| a.value_constraint.as_deref())
                        .or_else(|| decl.and_then(|d| d.value_constraint.as_deref()))
                        .filter(|_| explicit.is_none());
                    let Some(value) = explicit.or_else(|| supplied.map(|v| v.text.as_str())) else {
                        continue;
                    };
                    if let Some(kind) = decl.and_then(|d| {
                        self.simple_value_kind(&d.type_ref, self.resolve_type(&d.type_ref))
                    }) {
                        self.typed_value(
                            doc,
                            ValueContext {
                                node: owner,
                                fixed: supplied,
                                item: 0,
                            },
                            value,
                            &kind,
                        )
                    } else {
                        Some(vec![AtomicKey::Text(value.to_string())])
                    }
                }
            };
            // An invalid union value has no selected member. It cannot
            // contribute a key equivalent to a valid empty list.
            if let Some(value) = value {
                tuple.push(value);
            }
        }
        if tuple.len() == c.fields.len() {
            Ok(Some(tuple))
        } else if c.kind == IdentityConstraintKind::Key {
            Err("field value missing".to_string())
        } else {
            Ok(None)
        }
    }
}

/// Fields and selectors share a path grammar (XSD 1.1 §§3.11.6.2–3).
/// Attribute identity includes the owner and the expanded name. This
/// distinguishes two equal-valued attributes from two paths to one attribute.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Match<'a> {
    Element(NodeId),
    Attribute(NodeId, Option<&'a str>, &'a str),
}

fn idc_select_nodes(
    doc: &Document,
    scope: &IdentityScope,
    context: NodeId,
    selector: &str,
    namespaces: &HashMap<String, String>,
) -> Vec<NodeId> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    for path in selector.split('|') {
        visit_path(doc, scope, context, path, namespaces, |item| {
            if let Match::Element(node) = item {
                // A broad selector must not scan the result for each insertion.
                if seen.insert(node) {
                    results.push(node);
                }
            }
        });
    }
    results
}

fn path_steps(path: &str) -> (bool, &str) {
    let path = path.trim_matches(crate::parser::is_xml_whitespace);
    match path.strip_prefix('.').and_then(|s| {
        s.trim_start_matches(crate::parser::is_xml_whitespace)
            .strip_prefix("//")
    }) {
        Some(steps) => (true, steps),
        None => (false, path),
    }
}

fn axis_and_test(step: &str) -> (&str, &str) {
    if let Some(test) = step.strip_prefix('@') {
        (
            "attribute",
            test.trim_matches(crate::parser::is_xml_whitespace),
        )
    } else if let Some((axis, test)) = step.split_once("::") {
        (
            axis.trim_matches(crate::parser::is_xml_whitespace),
            test.trim_matches(crate::parser::is_xml_whitespace),
        )
    } else {
        ("child", step)
    }
}

/// A malformed expression must not silently become an empty result set.
/// Only the last step of a field may use the attribute axis (§3.11.6).
pub(super) fn check_xpath(
    expression: &str,
    namespaces: &HashMap<String, String>,
    field: bool,
) -> crate::error::XmlResult<()> {
    use crate::writer::is_valid_xml_ncname;
    for branch in expression.split('|') {
        let (_, steps) = path_steps(branch);
        let mut steps = steps.split('/').peekable();
        while let Some(step) = steps.next() {
            let step = step.trim_matches(crate::parser::is_xml_whitespace);
            if step == "." {
                continue;
            }
            let (axis, test) = axis_and_test(step);
            let valid_axis =
                axis == "child" || (field && axis == "attribute" && steps.peek().is_none());
            let valid_test = match test.split_once(':') {
                Some((prefix, local)) => {
                    is_valid_xml_ncname(prefix)
                        && namespaces.contains_key(prefix)
                        && (local == "*" || is_valid_xml_ncname(local))
                }
                None => test == "*" || is_valid_xml_ncname(test),
            };
            if !valid_axis || !valid_test {
                return Err(crate::error::XmlError::validation(format!(
                    "Invalid identity-constraint {} XPath '{}'",
                    if field { "field" } else { "selector" },
                    expression
                )));
            }
        }
    }
    Ok(())
}

/// Evaluate a single branch of a union. The optional prefix `.//` is
/// descendant-or-self followed by a path, so `.//@id` includes the
/// attribute of the context element as well as those of its descendants.
fn visit_path<'a>(
    doc: &'a Document,
    scope: &'a IdentityScope,
    context: NodeId,
    path: &str,
    namespaces: &HashMap<String, String>,
    mut visit: impl FnMut(Match<'a>),
) {
    let (descendants, path) = path_steps(path);
    let mut candidates = vec![context];
    if descendants {
        // Iterative traversal also works for deep programmatically built DOMs.
        let mut stack = doc.children(context);
        stack.reverse();
        while let Some(node) = stack.pop() {
            if doc.element_qname_parts(node).is_some() {
                candidates.push(node);
                let mut children = doc.children(node);
                children.reverse();
                stack.extend(children);
            }
        }
    }
    let mut steps = path.split('/').peekable();
    while let Some(step) = steps.next() {
        let step = step.trim_matches(crate::parser::is_xml_whitespace);
        if step == "." {
            continue;
        }
        let (axis, test) = axis_and_test(step);
        match axis {
            "attribute" if steps.peek().is_none() => {
                for node in candidates {
                    let Some(element) = scope.elements.get(&node) else {
                        continue;
                    };
                    if let Some(elem) = doc.element(node) {
                        for attr in &elem.attributes {
                            let ns = attr.name.namespace_uri.as_deref();
                            let name = &attr.name.local_name;
                            if element.skip_wildcard_attributes
                                && !element
                                    .attributes
                                    .as_ref()
                                    .is_some_and(|attrs| attrs.find_attr(ns, name).is_some())
                                && !(ns == Some(super::XSI_NAMESPACE)
                                    && matches!(
                                        &**name,
                                        "nil"
                                            | "type"
                                            | "schemaLocation"
                                            | "noNamespaceSchemaLocation"
                                    ))
                            {
                                continue;
                            }
                            if name_matches(ns, name, test, namespaces, true) {
                                visit(Match::Attribute(node, ns, name));
                            }
                        }
                    }
                    // Defaults are present in the assessed infoset, even
                    // though validation does not modify the source DOM.
                    if let Some(attrs) = &element.attributes {
                        attrs.for_each_active(|attr| {
                            let ns = attr.namespace.as_deref();
                            let name = &attr.name;
                            if (attr.value_constraint.is_some() || attr.is_ref)
                                && name_matches(ns, name, test, namespaces, true)
                                && doc.get_attribute_exact(node, ns, name).is_none()
                            {
                                visit(Match::Attribute(node, ns, name));
                            }
                        });
                    }
                }
                return;
            }
            "child" => {
                let mut next = Vec::new();
                for parent in candidates {
                    for child in doc.children_iter(parent) {
                        if let Some((ns, _, local)) = doc.element_qname_parts(child) {
                            if name_matches(ns, local, test, namespaces, false) {
                                next.push(child);
                            }
                        }
                    }
                }
                if next.is_empty() {
                    return;
                }
                candidates = next;
            }
            _ => return,
        }
    }
    for node in candidates {
        // Skipped subtrees have no assessment record. Neither selectors
        // nor fields count those nodes (§3.11.4 clauses 1 and 3).
        if scope.elements.contains_key(&node) {
            visit(Match::Element(node));
        }
    }
}

fn name_matches(
    ns: Option<&str>,
    local: &str,
    test: &str,
    namespaces: &HashMap<String, String>,
    attribute: bool,
) -> bool {
    if test == "*" {
        return true;
    }
    if let Some((prefix, name)) = test.split_once(':') {
        return (name == "*" || name == local)
            && namespaces
                .get(prefix)
                .is_some_and(|uri| Some(uri.as_str()) == ns);
    }
    // XPath's default element namespace never applies to attributes.
    let default = if attribute {
        None
    } else {
        namespaces.get("").map(String::as_str)
    };
    test == local && default == ns
}

/// Parse a decimal string into a normalized form for comparison.
/// Returns None if the string is not a valid decimal number.
fn idc_parse_decimal(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }

    // Check if it looks like a decimal number
    let mut chars = s.chars().peekable();
    let negative = if chars.peek() == Some(&'-') {
        chars.next();
        true
    } else if chars.peek() == Some(&'+') {
        chars.next();
        false
    } else {
        false
    };

    let remaining: String = chars.collect();
    if remaining.is_empty() {
        return None;
    }

    // Split on decimal point
    let (int_part, frac_part) = if let Some(dot_pos) = remaining.find('.') {
        (&remaining[..dot_pos], &remaining[dot_pos + 1..])
    } else {
        (remaining.as_str(), "")
    };

    // Validate: all digits
    if !int_part.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if !frac_part.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }

    // Normalize: strip leading zeros from integer part, strip trailing zeros from fraction
    let int_normalized = int_part.trim_start_matches('0');
    let int_normalized = if int_normalized.is_empty() {
        "0"
    } else {
        int_normalized
    };

    let frac_normalized = frac_part.trim_end_matches('0');

    // Check for zero
    if int_normalized == "0" && frac_normalized.is_empty() {
        return Some("0".to_string()); // Normalize +0 and -0 to "0"
    }

    let sign = if negative { "-" } else { "" };
    if frac_normalized.is_empty() {
        Some(format!("{}{}", sign, int_normalized))
    } else {
        Some(format!("{}{}.{}", sign, int_normalized, frac_normalized))
    }
}
