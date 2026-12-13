//! XSD 1.1 Part 1 §3.13. The internal XPath engine supports a subset of
//! XPath 2.0 tests. Reject unsupported syntax, functions and variables at
//! schema construction, including references in short-circuited branches.
//! Values use the XPath engine's lexical and floating-point conversions.

use std::{collections::HashMap, sync::Arc};

use crate::dom::{Document, NodeId, NodeKind, QName};
use crate::error::{ValidationError, XmlError, XmlResult};
use crate::xpath::CompiledXPath;

use super::identity::IdentityScope;
use super::types::{
    ComplexTypeCache, ComplexTypeDef, EffectiveAttrs, SegList, ValueConstraint, XsdValidator,
};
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

    /// The caller supplies the isolated XPath tree for this particular host.
    pub(super) fn evaluate(&self, doc: &Document, node: NodeId) -> XmlResult<bool> {
        self.compiled.evaluate_xsd_test(doc, node, &self.namespaces)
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

impl XsdValidator {
    pub(super) fn validate_assertions(
        &self,
        doc: &Document,
        node: NodeId,
        tests: &SegList<XPathTest>,
        context: (&EffectiveAttrs, Option<&ValueConstraint>),
        scope: &IdentityScope,
        errors: &mut Vec<ValidationError>,
    ) {
        let (mut tree, root) = assertion_subtree(doc, node, |tree, source, copy| {
            let (attrs, supplied) = if source == node {
                (Some(context.0), context.1)
            } else if let Some(assessed) = scope.elements.get(&source) {
                (assessed.attributes.as_deref(), assessed.supplied.as_deref())
            } else {
                // Skipped descendants have no schema-supplied values.
                return;
            };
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
            if let Some(value) = supplied {
                let text = tree.create_text(value.text.clone());
                tree.append_child_unchecked(copy, text);
            }
        });
        // Index document order and virtual attributes before detaching the
        // context element. Its internal order and attributes are unchanged.
        tree.prepare_xpath();
        tree.detach(root);
        for test in tests.segments().iter() {
            let message = match test.evaluate(&tree, root) {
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
            Some(NodeKind::Text(s) | NodeKind::CData(s)) => tree.create_text(s.clone()),
            _ => continue,
        };
        tree.append_child_unchecked(parent, copy);
    }
    let root = tree
        .document_element()
        .expect("assertion context is an element");
    (tree, root)
}
