//! XSD 1.1 Part 1 §3.13. The internal XPath engine supports a subset of
//! XPath 2.0 tests. Reject unsupported syntax, functions and variables at
//! schema construction, including references in short-circuited branches.
//! General comparisons use assessed values or the untyped operands of
//! §3.12 type alternatives. Scalar expressions retain XPath engine conversions.

use std::{collections::HashMap, mem::discriminant, sync::Arc};

use crate::dom::{Document, NodeId, NodeKind, QName};
use crate::error::{ValidationError, XmlError, XmlResult};
use crate::xpath::{string_value_of_node, Comparison, CompiledXPath, EvalBudget, Peer, XPathValue};

use super::builtins::ValueContext;
use super::identity::{AtomicKey, IdentityScope};
use super::types::{BuiltInType, ComplexTypeCache, ComplexTypeDef, SegList, XsdValidator};
use super::SchemaAttributes;

#[derive(Debug, Clone)]
pub(super) struct XPathTest {
    pub(super) source: String,
    namespaces: HashMap<String, String>,
    compiled: Arc<CompiledXPath>,
}

impl XPathTest {
    pub(super) fn parse(doc: &Document, node: NodeId) -> XmlResult<Self> {
        let host = doc.element(node).expect("XPath host element");
        let source = host
            .schema_attribute("test")
            .ok_or_else(|| XmlError::validation("Missing XPath test"))?;
        let namespaces = super::parser::xpath_namespaces(doc, node);
        let compiled = CompiledXPath::compile_xsd_test(source, &namespaces).map_err(|e| {
            XmlError::validation(format!(
                "Invalid or unsupported xs:{} test '{source}' at line {}: {e}",
                host.name.local_name,
                doc.node_line(node)
            ))
        })?;
        Ok(Self {
            source: source.to_string(),
            namespaces,
            compiled: Arc::new(compiled),
        })
    }

    /// Section 3.8.6.3 permits a conservative comparison of type tests.
    /// Include the static namespace bindings, including the XPath default.
    pub(super) fn same_expression(&self, other: &Self) -> bool {
        self.source == other.source && self.namespaces == other.namespaces
    }

    /// The caller supplies the isolated XPath tree for this particular host.
    pub(super) fn evaluate(&self, doc: &Document, node: NodeId) -> XmlResult<bool> {
        // Type alternatives see the unassessed attributes (Structures §3.12.4).
        self.evaluate_with_values(doc, node, &HashMap::new())
    }

    fn evaluate_with_values(
        &self,
        doc: &Document,
        node: NodeId,
        values: &HashMap<NodeId, Vec<AtomicKey>>,
    ) -> XmlResult<bool> {
        let operand = |id| match values.get(&id) {
            Some(keys) => Operand::Assessed(keys),
            None => Operand::Untyped(string_value_of_node(doc, id)),
        };
        let compare = |a, b: Peer<'_>, op, budget: &EvalBudget| {
            if values.get(&a).is_some_and(Vec::is_empty)
                || matches!(b, Peer::Node(id) if values.get(&id).is_some_and(Vec::is_empty))
            {
                return Ok(false);
            }
            let left = operand(a);
            let right = match b {
                Peer::Node(id) => operand(id),
                Peer::Scalar(value) => Operand::Scalar(value),
            };
            // The evaluator charged for the first pair. Charge extra
            // list items only as visited, sharing the expression budget.
            let mut first = true;
            for l in left.items() {
                for r in right.items() {
                    if !first {
                        budget.charge(1)?;
                    }
                    first = false;
                    if xpath_atomic_compare(l, r, op)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        };
        self.compiled
            .evaluate_xsd_test(doc, node, &self.namespaces, &compare)
    }
}

impl ComplexTypeDef {
    /// Both restriction and extension inherit every assertion of the base.
    pub(super) fn effective_assertions(
        &self,
        base: Option<&ComplexTypeCache>,
    ) -> Option<Arc<SegList<XPathTest>>> {
        match base.and_then(|cache| cache.assertions.as_ref()) {
            Some(inherited) => Some(SegList::extend(inherited, self.assertions.clone())),
            None if self.assertions.is_empty() => None,
            None => Some(SegList::root(self.assertions.clone())),
        }
    }
}

/// A recorded empty sequence must never fall back to the node's string value.
enum Operand<'a> {
    Assessed(&'a [AtomicKey]),
    Untyped(String),
    Scalar(&'a XPathValue),
}

impl Operand<'_> {
    fn items(&self) -> impl Iterator<Item = Atom<'_>> {
        let (keys, single): (&[AtomicKey], _) = match self {
            Self::Assessed(keys) => (keys, None),
            Self::Untyped(text) => (&[], Some(Atom::Untyped(text))),
            Self::Scalar(value) => (
                &[],
                Some(match value {
                    XPathValue::String(text) => Atom::Text(text),
                    XPathValue::Boolean(flag) => Atom::Boolean(*flag),
                    XPathValue::Number(n) => Atom::Double(*n),
                    XPathValue::NodeSet(_) => unreachable!(),
                }),
            ),
        };
        keys.iter().map(Atom::from_key).chain(single)
    }
}

/// Borrow the assessed keys. Numeric promotion is specific to XPath and
/// must not change the equality or hash of an identity-constraint key.
#[derive(Clone, Copy)]
enum Atom<'a> {
    Untyped(&'a str),
    Text(&'a str),
    Boolean(bool),
    Decimal(&'a str),
    Float(&'a str),
    Double(f64),
    Other(&'a AtomicKey),
}

impl<'a> Atom<'a> {
    fn from_key(key: &'a AtomicKey) -> Self {
        match key {
            AtomicKey::Text(x) => Self::Text(x),
            AtomicKey::Boolean(x) => Self::Boolean(*x),
            AtomicKey::Decimal(x) => Self::Decimal(x),
            AtomicKey::Other(t, x) if *t == discriminant(&BuiltInType::AnyURI) => Self::Text(x),
            AtomicKey::Other(t, x) if *t == discriminant(&BuiltInType::Float) => Self::Float(x),
            AtomicKey::Other(t, x) if *t == discriminant(&BuiltInType::Double) => {
                Self::Double(x.parse().unwrap_or(f64::NAN))
            }
            _ => Self::Other(key),
        }
    }

    /// XPath 2.0 §3.5.2 casts untypedAtomic against the individual peer.
    fn cast(self, peer: Atom<'_>) -> XmlResult<Self> {
        let Self::Untyped(text) = self else {
            return Ok(self);
        };
        let trimmed = text.trim_matches(crate::parser::is_xml_whitespace);
        match peer {
            Atom::Text(_) | Atom::Untyped(_) => Ok(Self::Text(text)),
            Atom::Decimal(_) | Atom::Float(_) | Atom::Double(_) => {
                super::builtins::parse_double(trimmed)
                    .map(Self::Double)
                    .ok_or_else(|| XmlError::xpath("FORG0001: invalid double"))
            }
            Atom::Boolean(_) => match trimmed {
                "true" | "1" => Ok(Self::Boolean(true)),
                "false" | "0" => Ok(Self::Boolean(false)),
                _ => Err(XmlError::xpath("FORG0001: invalid boolean")),
            },
            Atom::Other(_) => Err(XmlError::xpath("XPTY0004: unsupported untyped conversion")),
        }
    }
}

fn xpath_atomic_compare(left: Atom<'_>, right: Atom<'_>, op: Comparison) -> XmlResult<bool> {
    use Atom::*;
    let order = match (left.cast(right)?, right.cast(left)?) {
        (Text(a), Text(b)) => Some(a.cmp(b)),
        (Boolean(a), Boolean(b)) => Some(a.cmp(&b)),
        (Decimal(a), Decimal(b)) => super::decimal::compare_decimal_strings(a, b),
        (Float(a), Float(b) | Decimal(b)) | (Decimal(a), Float(b)) => {
            super::builtins::compare_facet_values(a, b, &BuiltInType::Float)
        }
        // A float key already contains the value rounded to single precision.
        (Double(a), Double(b)) => a.partial_cmp(&b),
        (Double(a), Decimal(b) | Float(b)) => a.partial_cmp(&b.parse().unwrap_or(f64::NAN)),
        (Decimal(a) | Float(a), Double(b)) => a.parse::<f64>().unwrap_or(f64::NAN).partial_cmp(&b),
        (Other(a), Other(b)) => {
            use AtomicKey::{Name, Temporal};
            let comparable = match (a, b) {
                (Temporal(x, l), Temporal(y, r))
                    if x == y
                        && !op.equality()
                        && [BuiltInType::DateTime, BuiltInType::Date, BuiltInType::Time]
                            .iter()
                            .any(|ty| discriminant(ty) == *x) =>
                {
                    return Ok(op.matches(super::builtins::compare_temporal_instants(l, r)))
                }
                (Name(x, ..), Name(y, ..)) => x == y,
                (AtomicKey::Other(x, _), AtomicKey::Other(y, _))
                | (Temporal(x, _), Temporal(y, _))
                | (Temporal(x, _), AtomicKey::Other(y, _))
                | (AtomicKey::Other(x, _), Temporal(y, _)) => x == y,
                _ => false,
            };
            if !comparable || !op.equality() {
                return Err(XmlError::xpath("XPTY0004: incomparable assessed values"));
            }
            return Ok((a == b) == matches!(op, Comparison::Eq));
        }
        _ => return Err(XmlError::xpath("XPTY0004: incomparable assessed values")),
    };
    Ok(op.matches(order))
}

impl XsdValidator {
    pub(super) fn validate_assertions(
        &self,
        doc: &Document,
        node: NodeId,
        tests: &SegList<XPathTest>,
        scope: &IdentityScope,
        errors: &mut Vec<ValidationError>,
    ) {
        let mut assessed = Vec::new();
        let (mut tree, root) = assertion_subtree(doc, node, |tree, source, copy| {
            let Some(element) = scope.elements.get(&source) else {
                // Skipped descendants have no schema-supplied values.
                return;
            };
            let attrs = element.attributes.as_deref();
            let supplied = element.supplied.as_deref();
            assessed.push((source, copy, element));
            if let Some(attrs) = attrs {
                attrs.for_each_active(|attr| {
                    let ns = attr.namespace.as_deref();
                    if attr.required || doc.get_attribute_exact(source, ns, &attr.name).is_some() {
                        return;
                    }
                    let default = attr.value_constraint.as_deref().or_else(|| {
                        if !attr.is_ref {
                            return None;
                        }
                        self.lookup_global_attr(ns, &attr.name)?
                            .value_constraint
                            .as_deref()
                    });
                    if let Some(value) = default {
                        let name = match ns {
                            Some(uri) => QName::with_namespace(uri.to_string(), attr.name.clone()),
                            None => QName::local(attr.name.clone()),
                        };
                        tree.element_mut(copy)
                            .unwrap()
                            .set_attribute(name, value.text.clone().into());
                    }
                });
            }
            if let Some(value) = supplied.filter(|v| !v.text.is_empty()) {
                let text = tree.create_text(value.text.clone());
                tree.append_child_unchecked(copy, text);
            }
        });
        // Index document order and virtual attributes before detaching the
        // context element. Its internal order and attributes are unchanged.
        tree.prepare_xpath();
        tree.detach(root);
        // §3.13.4.1. Atomize assessed nodes for comparisons without
        // rewriting their lexical values (which string() must still see).
        let mut values = HashMap::new();
        for (source, copy, element) in assessed {
            let attrs = element.attributes.as_deref();
            if element.nilled {
                values.insert(copy, Vec::new());
            } else if let Some(kind) = &element.kind {
                let ctx = ValueContext::new(source, element.supplied.as_deref());
                if let Some(keys) = self.typed_value(doc, ctx, &tree.text_content_deep(copy), kind)
                {
                    values.insert(copy, keys);
                }
            }
            for &id in tree.get_attribute_nodes(copy) {
                let Some(NodeKind::Attribute(name, text)) = tree.node_kind(id) else {
                    continue;
                };
                let (ns, local) = (name.namespace_uri.as_deref(), name.local_name.as_ref());
                let usage = attrs.and_then(|a| a.find_attr(ns, local));
                if usage.is_none() && element.skip_wildcard_attributes {
                    continue;
                }
                let Some(decl) = usage
                    .filter(|a| !a.is_ref)
                    .or_else(|| self.lookup_global_attr(ns, local))
                else {
                    continue;
                };
                let Some(kind) =
                    self.simple_value_kind(&decl.type_ref, self.resolve_type(&decl.type_ref))
                else {
                    continue;
                };
                let fixed = usage
                    .and_then(|a| a.value_constraint.as_deref())
                    .or(decl.value_constraint.as_deref())
                    .filter(|_| doc.get_attribute_exact(source, ns, local).is_none());
                let ctx = ValueContext::new(source, fixed);
                if let Some(keys) = self.typed_value(doc, ctx, text, &kind) {
                    values.insert(id, keys);
                }
            }
        }
        for test in tests.segments().iter() {
            let message = match test.evaluate_with_values(&tree, root, &values) {
                Ok(true) => continue,
                Ok(false) => format!("Assertion '{}' failed", test.source),
                Err(err) => format!("Assertion '{}' failed: {err}", test.source),
            };
            errors.push(ValidationError {
                message,
                line: Some(doc.node_line(node)),
                column: Some(doc.node_column(node)),
            });
        }
    }
}

/// §3.13.4.1 clauses 1.2–3 exclude comments, processing instructions,
/// ancestors and siblings. Copy iteratively to handle deep programmatic DOMs.
fn assertion_subtree<'a>(
    doc: &Document<'a>,
    node: NodeId,
    mut supply: impl FnMut(&mut Document<'a>, NodeId, NodeId),
) -> (Document<'a>, NodeId) {
    let mut tree = Document::new();
    let mut pending = vec![(node, tree.root())];
    while let Some((source, parent)) = pending.pop() {
        let copy = match doc.node_kind(source) {
            Some(NodeKind::Element(elem)) => {
                let target = tree.create_element(elem.name.clone());
                tree.element_mut(target).unwrap().attributes = elem.attributes.clone();
                supply(&mut tree, source, target);
                let start = pending.len();
                pending.extend(doc.children_iter(source).map(|child| (child, target)));
                pending[start..].reverse();
                target
            }
            // XDM §6.7.1: after omitting comments and PIs, adjacent
            // character items form one nonempty text node per run.
            Some(NodeKind::Text(s) | NodeKind::CData(s)) if !s.is_empty() => {
                if let Some(NodeKind::Text(run)) = tree
                    .last_child(parent)
                    .and_then(|last| tree.node_kind_mut(last))
                {
                    run.to_mut().push_str(s);
                    continue;
                }
                tree.create_text(s.clone())
            }
            _ => continue,
        };
        tree.append_child_unchecked(parent, copy);
    }
    let root = tree
        .document_element()
        .expect("assertion context is an element");
    (tree, root)
}
