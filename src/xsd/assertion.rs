//! XSD 1.1 Part 1 §3.13. The internal XPath engine supports a subset of
//! XPath 2.0 tests. Reject unsupported syntax, functions and variables at
//! schema construction, including references in short-circuited branches.
//! Equality between assessed nodes uses their typed values. Other operations
//! retain the XPath engine's lexical and floating-point conversions.

use std::{collections::HashMap, sync::Arc};

use crate::dom::{Document, NodeId, NodeKind, QName};
use crate::error::{ValidationError, XmlError, XmlResult};
use crate::xpath::CompiledXPath;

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
        self.compiled
            .evaluate_xsd_test(doc, node, &self.namespaces, None)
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

/// XPath general comparisons promote each numeric pair independently.
/// Identity constraints retain their own equality and hashing rules.
fn xpath_atomic_equal(left: &AtomicKey, right: &AtomicKey) -> XmlResult<bool> {
    // Float keys already contain the value rounded to single precision.
    fn numeric(key: &AtomicKey) -> Option<(BuiltInType, &str)> {
        use std::mem::discriminant;
        match key {
            AtomicKey::Decimal(value) => Some((BuiltInType::Decimal, value)),
            AtomicKey::Other(kind, value) if *kind == discriminant(&BuiltInType::Float) => {
                Some((BuiltInType::Float, value))
            }
            AtomicKey::Other(kind, value) if *kind == discriminant(&BuiltInType::Double) => {
                Some((BuiltInType::Double, value))
            }
            _ => None,
        }
    }
    let (Some((a, x)), Some((b, y))) = (numeric(left), numeric(right)) else {
        use AtomicKey::*;
        let compatible = match (left, right) {
            (Text(_), Text(_)) | (Boolean(_), Boolean(_)) => true,
            (Name(x, ..), Name(y, ..)) => x == y,
            (Other(x, _), Other(y, _))
            | (Temporal(x, _), Temporal(y, _))
            | (Temporal(x, _), Other(y, _))
            | (Other(x, _), Temporal(y, _)) => x == y,
            // XPath promotes anyURI to string.
            (Text(a), Other(t, b)) | (Other(t, b), Text(a))
                if *t == std::mem::discriminant(&BuiltInType::AnyURI) =>
            {
                return Ok(a == b)
            }
            _ => false,
        };
        return if compatible {
            Ok(left == right)
        } else {
            Err(XmlError::xpath("XPTY0004: incomparable assessed values"))
        };
    };
    Ok(match (a, b) {
        (BuiltInType::Decimal, BuiltInType::Decimal) => x == y,
        (BuiltInType::Double, _) | (_, BuiltInType::Double) => {
            matches!((x.parse::<f64>(), y.parse::<f64>()), (Ok(a), Ok(b)) if a == b)
        }
        _ => matches!((x.parse::<f32>(), y.parse::<f32>()), (Ok(a), Ok(b)) if a == b),
    })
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
                let ctx = ValueContext {
                    node: source,
                    fixed: element.supplied.as_deref(),
                    item: 0,
                };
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
                let ctx = ValueContext {
                    node: source,
                    fixed,
                    item: 0,
                };
                if let Some(keys) = self.typed_value(doc, ctx, text, &kind) {
                    values.insert(id, keys);
                }
            }
        }
        let compare = |a, b: Option<NodeId>, unequal, budget: &crate::xpath::EvalBudget| {
            let left = values.get(&a);
            let right = b.and_then(|id| values.get(&id));
            // An empty atomized sequence has no pairs even if the other
            // operand is untyped and would normally trigger fallback.
            if left.is_some_and(Vec::is_empty) || right.is_some_and(Vec::is_empty) {
                return Ok(Some(false));
            }
            let (Some(left), Some(right)) = (left, right) else {
                return Ok(None);
            };
            // XPath already charged one visit per node pair. Atomizing a
            // list can expand that pair. Charge only items actually visited.
            let mut first = true;
            for l in left {
                for r in right {
                    if !first {
                        budget.charge(1)?;
                    }
                    first = false;
                    if unequal != xpath_atomic_equal(l, r)? {
                        return Ok(Some(true));
                    }
                }
            }
            Ok(Some(false))
        };
        for test in tests.segments().iter() {
            let message =
                match test
                    .compiled
                    .evaluate_xsd_test(&tree, root, &test.namespaces, Some(&compare))
                {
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
