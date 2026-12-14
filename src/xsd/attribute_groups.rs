//! Attribute group definitions form a graph. XSD 1.1 §3.6.2.1 requires
//! transitive closure even for a cycle of references.

use std::collections::{HashMap, HashSet};

use super::builder::SchemaSource;
use crate::error::{XmlError, XmlResult};

use super::parser::{parse_attribute_group_def, resolve_component_ref};
use super::types::{AttributeGroupDef, AttributeWildcard, QNameKey, XsdValidator};
use super::{is_xs_element, SchemaAttributes};

struct Definition {
    local: AttributeGroupDef,
    references: Vec<QNameKey>,
}

/// Collect local declarations before expanding any references. This also
/// makes groups available to model groups appearing earlier in the document.
pub(super) fn build_attribute_groups(
    sources: &[SchemaSource<'_>],
    validator: &mut XsdValidator,
) -> XmlResult<()> {
    let mut definitions = HashMap::new();
    let mut order = Vec::new();
    for source in sources {
        let doc = source.doc;
        for (node, replacement) in source.groups("attributeGroup") {
            let group = doc.element(node).unwrap();
            let name = group
                .schema_attribute("name")
                .ok_or_else(|| XmlError::validation("Top-level attributeGroup requires a name"))?;
            let key = (source.target.clone(), name.to_string());
            // A replacement's own reference denotes the previous version.
            // NUL keeps saved versions outside the XML name space.
            let original = if replacement {
                let previous = definitions.remove(&key).ok_or_else(|| {
                    XmlError::validation(format!(
                        "Missing original attributeGroup '{name}' in redefine"
                    ))
                })?;
                let saved = (source.target.clone(), format!("{name}\0{}", order.len()));
                definitions.insert(saved.clone(), previous);
                order.push(saved.clone());
                Some(saved)
            } else {
                if definitions.contains_key(&key) {
                    return Err(XmlError::validation(format!(
                        "Duplicate attributeGroup definition: {name}"
                    )));
                }
                order.push(key.clone());
                None
            };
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
                let mut dependency = resolve_component_ref(doc, child, reference, &source.target)?;
                if let Some(saved) = &original {
                    if dependency == key {
                        dependency = saved.clone();
                    }
                }
                references.push(dependency);
            }
            // Resolve wildcard tokens in the effective namespace, before
            // intersecting with any referenced group's constraint.
            let mut local =
                parse_attribute_group_def(doc, node, &source.target, &validator.global_attributes)?;
            if source.chameleon {
                super::composition::chameleon_fixup_attribute_decls(
                    &mut local.attributes,
                    &source.target,
                );
            }
            definitions.insert(key, Definition { local, references });
        }
    }

    // Iterative Kosaraju traversal. Finish dependencies first and
    // identify precisely the groups that can reach one another. Only
    // within a cycle can the first wildcard depend on the entry point.
    let mut reverse: HashMap<_, Vec<_>> = HashMap::new();
    let mut finished = Vec::new();
    let mut seen = HashSet::new();
    for root in &order {
        let mut stack = vec![(root, false)];
        while let Some((key, exit)) = stack.pop() {
            if exit {
                finished.push(key);
            } else if seen.insert(key) {
                stack.push((key, true));
                for dep in &definitions[key].references {
                    if definitions.contains_key(dep) {
                        reverse.entry(dep).or_default().push(key);
                        stack.push((dep, false));
                    }
                }
            }
        }
    }
    let mut component = HashMap::new();
    let mut component_order = Vec::new();
    for (id, &root) in finished.iter().enumerate().rev() {
        let mut stack = vec![root];
        while let Some(key) = stack.pop() {
            if let std::collections::hash_map::Entry::Vacant(slot) = component.entry(key) {
                slot.insert(id);
                component_order.push(key);
                stack.extend(reverse.get(key).into_iter().flatten().copied());
            }
        }
    }

    // Finish whole components in dependency order. A vertex inside
    // a cycle may have finished earlier than an outgoing dependency.
    for root in component_order.into_iter().rev() {
        let mut attributes = Vec::new();
        let mut wildcard: Option<AttributeWildcard> = None;
        let mut names = HashMap::new();
        let mut visited = HashSet::new();
        let mut pending = vec![root];
        while let Some(key) = pending.pop() {
            if !visited.insert(key) {
                continue;
            }
            #[cfg(test)]
            GROUP_VISITS.with(|n| n.set(n.get() + 1));
            let group = if component.get(key) == component.get(root) {
                let def = &definitions[key];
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
                    current.intersect_with(next);
                } else {
                    wildcard = Some(next.clone());
                }
            }
        }
        validator.attribute_groups.insert(
            root.clone(),
            AttributeGroupDef {
                attributes,
                wildcard,
            },
        );
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static GROUP_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn acyclic_attribute_groups_visit_each_dependency_once() {
    use std::fmt::Write;
    let mut xml = String::from("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>");
    const N: usize = 1024;
    for i in 1..N {
        write!(
            xml,
            "<xs:attributeGroup name='g{i}'><xs:attributeGroup ref='g{}'/></xs:attributeGroup>",
            i - 1
        )
        .unwrap();
    }
    xml.push_str("<xs:attributeGroup name='g0'/></xs:schema>");
    GROUP_VISITS.with(|n| n.set(0));
    XsdValidator::from_schema(&crate::parse(&xml).unwrap()).unwrap();
    // Count work, independent of host CPU load.
    assert_eq!(GROUP_VISITS.with(|n| n.get()), N + (N - 1));
}
