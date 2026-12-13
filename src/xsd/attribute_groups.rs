//! Attribute group definitions form a graph. XSD 1.1 §3.6.2.1 requires
//! transitive closure even for a cycle of references.

use std::collections::{HashMap, HashSet};

use crate::dom::{Document, NodeId};
use crate::error::{XmlError, XmlResult};

use super::parser::{parse_attribute_group_def, resolve_qname};
use super::types::{
    AttributeGroupDef, AttributeWildcard, NamespaceConstraint, QNameKey, XsdValidator,
};
use super::wildcard::intersect_namespace_constraints;
use super::{is_xs_element, SchemaAttributes};

struct Definition {
    local: AttributeGroupDef,
    references: Vec<QNameKey>,
}

/// Collect local declarations before expanding any references. This also
/// makes groups available to model groups appearing earlier in the document.
pub(super) fn build_attribute_groups(
    doc: &Document,
    schema: NodeId,
    validator: &mut XsdValidator,
) -> XmlResult<()> {
    let mut definitions = HashMap::new();
    let mut order = Vec::new();
    for node in doc.children_iter(schema) {
        let Some(group) = doc
            .element(node)
            .filter(|e| is_xs_element(e) && e.name.local_name == "attributeGroup")
        else {
            continue;
        };
        let name = group
            .schema_attribute("name")
            .ok_or_else(|| XmlError::validation("Top-level attributeGroup requires a name"))?;
        let key = (validator.target_namespace.clone(), name.to_string());
        if definitions.contains_key(&key) || validator.attribute_groups.contains_key(&key) {
            return Err(XmlError::validation(format!(
                "Duplicate attributeGroup definition: {name}"
            )));
        }
        let mut references = Vec::new();
        for child in doc.children_iter(node) {
            let Some(elem) = doc
                .element(child)
                .filter(|e| is_xs_element(e) && e.name.local_name == "attributeGroup")
            else {
                continue;
            };
            let reference = elem
                .schema_attribute("ref")
                .ok_or_else(|| XmlError::validation("Nested attributeGroup requires a ref"))?;
            references.push(resolve_qname(doc, child, reference, "ref")?);
        }
        // Supply no already-expanded groups. Every outgoing edge is
        // evaluated below, including edges to imported definitions.
        let local = parse_attribute_group_def(
            doc,
            node,
            &validator.target_namespace,
            &validator.global_attributes,
            &HashMap::new(),
        )?;
        order.push(key.clone());
        definitions.insert(key, Definition { local, references });
    }

    for root in order {
        let mut attributes = Vec::new();
        let mut wildcard: Option<AttributeWildcard> = None;
        let mut names = HashMap::new();
        let mut visited = HashSet::new();
        let mut pending = vec![&root];
        while let Some(key) = pending.pop() {
            if !visited.insert(key) {
                continue;
            }
            let group = if let Some(def) = definitions.get(key) {
                pending.extend(def.references.iter().rev());
                &def.local
            } else {
                validator.attribute_groups.get(key).ok_or_else(|| {
                    XmlError::validation(format!("Unresolved attributeGroup reference '{}'", key.1))
                })?
            };

            // Diamond paths revisit the same component and are ignored
            // above. Distinct uses of the same expanded name violate
            // ag-props-correct clause 2.
            for attr in &group.attributes {
                if attr.prohibited {
                    continue;
                }
                if let Some(previous) = names.insert((&attr.namespace, &attr.name), &attr.origin) {
                    // An imported group may already contain the same use
                    // through a second branch of this dependency graph.
                    if std::sync::Arc::ptr_eq(previous, &attr.origin) {
                        continue;
                    }
                    return Err(XmlError::validation(format!(
                        "Duplicate attribute use '{}' in attributeGroup '{}'",
                        attr.name, root.1
                    )));
                }
                attributes.push(attr.clone());
            }
            if let Some(next) = &group.wildcard {
                // §3.6.2.2 retains processContents from the local wildcard
                // or the first referenced wildcard, in document order.
                if let Some(current) = &mut wildcard {
                    current.namespace_constraint = intersect_namespace_constraints(
                        &current.namespace_constraint,
                        &next.namespace_constraint,
                    )
                    .unwrap_or_else(|| NamespaceConstraint::List(Vec::new()));
                } else {
                    wildcard = Some(next.clone());
                }
            }
        }
        validator.attribute_groups.insert(
            root,
            AttributeGroupDef {
                attributes,
                wildcard,
            },
        );
    }
    Ok(())
}
